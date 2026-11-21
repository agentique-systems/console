//! The host's side of a Full-level kernel (spec §4.2–§4.5, §4.9; ADR-102, K-0 in
//! `docs/progress/spikes/K.md` "The kernel channel contract (k0)").
//!
//! **Start.** The driver starts the shell from its bootstrap plan with the kernel channel
//! (`console_kernel::plan`, two inherited anonymous pipes) and reports
//! [`Engine::spawned`] with a [`KernelChannel`]. The engine writes `init` with a fresh
//! single-use token. Everything the terminal shows before the in-band hello marker with that
//! token is start-up output (spec §4.4 item 7). The kernel is ready once the hello marker, the
//! `hello` message, and its first `ready` have arrived; on Windows the kernel first moves to a
//! second channel whose ends it holds not inheritable (K-0 `rebind`, after the hello marker
//! only: a `hello` message alone could come from anything that read the channel first). Then
//! `kernel_hello` reports Full level with the kernel's directory.
//!
//! **Fallback (spec §4.2).** If the kernel is not ready within [`HELLO_TIMEOUT`] (counted only
//! while the engine takes output, so a hello that waits in the terminal for a daemon is not
//! given up, and only for a launch with a fallback run or a shell with Prompt level to
//! continue at: without either there is nothing to fall back to, and a slow kernel can still
//! come up at Full level), or the hello is not K-0, or the
//! channel cannot be moved or ends first, the host closes the channel. A kernel that starts
//! later finds its channel closed and gives the terminal back to the shell. Then:
//!
//! * A shell whose kernel marks the prompt when it cannot run (PowerShell,
//!   [`KernelChannel::prompt`]) continues at Prompt level (`engine_prompt.rs`): the session
//!   waits for the shell's first prompt. A prompt the shell marked while the kernel was still
//!   starting (a kernel that could not use its channel marks it at once) is replayed then, so
//!   that a shell already at it is not waited for; it never ends the Full-level start by
//!   itself. If no prompt comes in time either, Raw level as below.
//! * Otherwise the session continues at Raw level as the launch's fallback run (host.md
//!   "Fallback to Raw level"): `kernel_hello` says Raw, then `run_started` for that run, with the
//!   screen as it is (the rows on it belong to the run; lines that scrolled off before stay
//!   start-up output); no daemon message is needed.
//!
//! **Runs.** `submit_run` → K-0 `run` with a fresh single-use token (only while the kernel is
//! ready and no run is in progress). The run's boundaries are its markers with that token,
//! at their exact byte positions (spec §4.3, §4.5): a marker with any other token, or one out
//! of order, is no boundary and is removed (logged at debug level, never with its content).
//!
//! * **Start** `S`: the background burst before it ends, the run's screen starts cleared with
//!   the modes kept (spec §5.3), `run_started`. Live input and an interrupt that arrived
//!   before it are written now: what the terminal held before the start marker was
//!   type-ahead, which the kernel discarded (spec §4.4 item 4, K.md deviation 3).
//! * **Output** `O` (optional, first one only): what the shell showed between `S` and `O` is
//!   its display of the command line, not output; the rows still on the screen are dropped.
//!   Rows that scrolled off before it remain the run's (a display taller than the screen).
//! * **End** `E`: the run's last lines, then `run_finished` once the kernel's `finished`
//!   (which travels on the channel, another stream) has brought the directory; meanwhile the
//!   engine takes no terminal output, so nothing after the end marker is attributed before the
//!   run's end is reported. If `finished` does not come within [`FINISHED_WAIT`], the run ends
//!   with the directory last known. The status: `Interrupted` if the host sent an interrupt
//!   for the run (spec §4.4 item 5: the host decides, not the exit status), or wrote a Ctrl-C
//!   key into it and a Ctrl-C ended it (`CtrlC`: its exit status is POSIX's 130 or the console
//!   host's STATUS_CONTROL_C_EXIT, or it ended within a second of the key), else the exit status of the end marker (`Unknown` without
//!   one).
//! * **The kernel exits** during a run: the run ends `Interrupted`, exit unknown (spec §4.5
//!   rule 3), unless its end marker had arrived.
//!
//! **Completion (spec §4.8, host 1.1 `complete`).** The kernel answers one request at a time,
//! and never runs completion code during a run. So a question goes to the kernel as K-0
//! `complete` only while the kernel is idle (it said `ready` after its last run, and no run is
//! handed over) and no other completion is outstanding; otherwise it is answered `busy` at once,
//! and `unavailable` at once by a kernel that cannot complete. The kernel's answer goes back,
//! with its `req`, on the connection the question came on; on a later connection it is dropped.
//! A question waits for the kernel at most [`COMPLETION_WAIT`]; then it is answered `busy`, and
//! the kernel's late answer is dropped. Once the kernel has been idle for [`WARM_UP_IDLE`] with
//! no run handed over, a kernel that answers `complete` gets one throw-away request
//! ([`WARM_UP`]), so that its shell loads its completion system before the user's first Tab.
//!
//! A run submitted while a completion is outstanding is handed over (`status` names it), but its
//! `run` line waits in the host until the kernel is done with the completion. An interrupt for
//! such a run withdraws it (host.md "Completion"): Ctrl-C goes to the kernel, for the
//! completion, and the run ends `Interrupted` without starting. A kernel whose completion code
//! runs with the user's SIGINT disposition (bash) abandons the completion and says `ready` again
//! (the question is answered `busy`). PowerShell takes Ctrl-C as a key while idle, and its
//! console host stops no pipeline inside `PSConsoleHostReadLine`, so `TabExpansion2` runs to its
//! end (the key is type-ahead, discarded at the next run, spec §4.4 item 4); runs submitted
//! meanwhile wait, and can be withdrawn the same way.
//!
//! The channel's end is not the shell's exit (K-0): a kernel whose channel ended takes no
//! further runs, and the run in progress goes on until its end marker or the kernel's exit.

use std::path::PathBuf;
use std::time::Duration;

use console_domain::completion::{CompletionItem, CompletionSource, Completions, KernelCompletion};
use console_domain::env::EnvPath;
use console_domain::ids::RunId;
use console_domain::input::InputEvent;
use console_domain::kernel::KernelLevel;
use console_domain::limits::{MAX_COMPLETION_DEADLINE_MS, MAX_COMPLETION_ITEMS};
use console_domain::run::RunStatus;
use console_kernel::message::PROTOCOL;
use console_kernel::{HostMessage, Marker, MessageError, PromptMarkers, ShellMessage, Token};
use console_protocol::host::{CompletionQuery, CompletionReply, HostEvent, Submission};
use console_terminal::VtScreen;

use super::{
    Action, Countdown, CtrlC, Engine, HostBody, KernelPhase, Mode, ProtocolError, Sink,
    WriteCredit, unsequenced,
};

/// How long a Full-level kernel has to become ready before the session falls back to Raw
/// level (spec §4.2) *(tunable)*. It counts only while the engine takes output. Generous,
/// because a first start of PowerShell from a cold disk takes seconds.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a kernel has to answer `rebind` with `rebound` (K-0) *(tunable)*.
pub const REBIND_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a run's end waits for the kernel's `finished` after its end marker *(tunable)*.
/// The kernels write both within microseconds; the two travel on different streams.
pub const FINISHED_WAIT: Duration = Duration::from_secs(1);

/// How the driver set up the kernel channel of a Full-level kernel (see
/// [`Engine::spawned`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelChannel {
    /// The kernel moves to a second channel after its hello (K-0 `rebind`): on Windows, where
    /// an inherited handle stays inheritable in the shell. POSIX kernels close their channel
    /// descriptors for every program they start instead.
    pub rebind: bool,
    /// The shell's prompt markers when its kernel cannot run (`console_kernel::BootstrapPlan::
    /// prompt`): the session then continues at Prompt level. `None`: at Raw level.
    pub prompt: Option<PromptMarkers>,
}

/// Where a Full-level kernel is in its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for the hello marker, the `hello` message, and the first `ready`.
    Starting,
    /// K-0 `rebind` asked for ([`Action::Rebind`]); `sent` once `rebind` went out.
    Rebinding { sent: bool },
    /// The kernel loop runs: it takes runs.
    Ready,
}

/// What arrived for a run before its start marker, kept in order until then.
enum Held {
    /// Live input, with its credit.
    Input(InputEvent, WriteCredit),
    /// An interrupt: Ctrl-C.
    Interrupt,
}

/// The run handed to a Full-level kernel and not finished yet.
struct Run {
    id: RunId,
    token: Token,
    started: bool,
    /// The first output marker arrived.
    output_marker: bool,
    /// The host sent an interrupt for the run (spec §4.4 item 5).
    interrupted: bool,
    /// The Ctrl-C keys written into it.
    ctrl_c: CtrlC,
    /// Live input and interrupts that arrived before the start marker, in order.
    held: Vec<Held>,
    /// The end marker arrived, with the exit status it carries.
    end: Option<Option<i32>>,
    /// The kernel's `finished` arrived, with the directory after the run.
    finished: Option<String>,
    /// The wait for `finished` after the end marker.
    wait: Countdown,
    /// Its `run` line, while a completion the kernel works on holds it in the host.
    unsent: Option<Vec<u8>>,
}

/// A completion request the kernel is working on (spec §4.8, K-0 `complete`). The kernel is
/// single-threaded: until it answers, it reads no further request (a run line sent meanwhile
/// waits in the channel).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Asked {
    /// The K-0 request number.
    req: u64,
    /// When it was sent, on the driver's monotonic clock (as of the last tick).
    since: Duration,
    /// The daemon's question it answers, until it is answered or [`COMPLETION_WAIT`] has
    /// passed; `None` for the warm-up.
    question: Option<Question>,
}

/// A daemon's `complete` that went to the kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Question {
    /// The daemon's `req`.
    req: u64,
    /// The connection it came on: the answer goes back on that one only.
    epoch: u64,
    /// The text before the cursor, which the kernel's `replaced` must end.
    before: String,
}

/// The state of a Full-level kernel (see the module documentation).
pub(super) struct Full {
    init: Token,
    rebind: bool,
    /// The shell's prompt markers when the kernel cannot run (see [`KernelChannel::prompt`]).
    prompt: Option<PromptMarkers>,
    /// The last prompt the shell marked while the kernel was starting, while nothing was shown
    /// after it: its prompt marker and, once it came, its input marker (see
    /// [`Engine::full_marker`]).
    prompt_seen: Vec<Marker>,
    phase: Phase,
    /// The `hello` message, with the kernel's process id if it gave one.
    hello: Option<Option<u32>>,
    /// The optional requests the kernel answers (from `hello`).
    capabilities: Vec<String>,
    hello_marker: bool,
    /// The directory of the first `ready`.
    ready: Option<String>,
    /// The wait for the kernel to become ready (while starting: only for a launch with a
    /// fallback run; while moving to its second channel: always).
    start: Option<Countdown>,
    run: Option<Run>,
    /// Since when the kernel waits for requests: its `ready` after the last run line arrived
    /// (on the driver's monotonic clock, as of the last tick). `None` while a run is handed.
    idle: Option<Duration>,
    /// The warm-up completion was sent.
    warmed: bool,
    asked: Option<Asked>,
    /// The next K-0 request number.
    next_req: u64,
    /// The channel ended: the kernel takes no further runs.
    closed: bool,
}

/// The throw-away completion that warms the shell's completion system once after its hello, so
/// that the user's first Tab does not stall (K.md "Cold start": a first `TabExpansion2` takes
/// 0.6 s to tens of seconds on a cold disk, later ones tens of milliseconds). Its answer is
/// dropped. A command prefix with few matches: it loads the command completion and the module
/// analysis behind it without building thousands of results (`Get-` kept Windows PowerShell 5.1
/// busy 28 s on an EC2 builder; this prefix 2.7 s, then 0.1 to 0.2 s).
pub(super) const WARM_UP: &str = "Get-ChildIt";

/// How long the kernel must have been idle, with no run handed, before the warm-up goes out
/// *(tunable)*: a run submitted right after the start does not wait behind it.
pub const WARM_UP_IDLE: Duration = Duration::from_secs(1);

/// How long a daemon's question waits for the kernel's answer: the longest deadline a daemon
/// gives (spec §4.8, `MAX_COMPLETION_DEADLINE_MS`). Then it is answered `busy`, and the
/// kernel's late answer is dropped by its request number; the kernel counts as busy until it
/// answers (it reads nothing else meanwhile).
pub const COMPLETION_WAIT: Duration = Duration::from_millis(MAX_COMPLETION_DEADLINE_MS as u64);

/// The byte an interrupt writes to the terminal (`console_pty::Pty::interrupt`).
const CTRL_C: u8 = 0x03;

/// What an interrupt for a handed run does (spec §4.4 item 5, §6.7).
pub(super) enum InterruptFate {
    /// The run has started: write Ctrl-C now.
    Write,
    /// The run went to the kernel and has not started: Ctrl-C is held for its start marker,
    /// in order with its input.
    Held,
    /// The run is held in the host behind a completion: Ctrl-C goes to the kernel's completion
    /// now, and the run is withdrawn (host.md "Completion": it ends `Interrupted` without
    /// starting).
    Withdraw,
    /// Not the handed run, or it has ended.
    Ignored,
}

/// What becomes of live input for the run in progress.
pub(super) enum InputFate {
    /// Write it now.
    Write(InputEvent),
    /// Held until the run's start marker.
    Held,
    /// The run has ended: dropped.
    Dropped,
}

/// A boundary that a marker with the right token makes.
enum Boundary {
    Hello,
    Start { run: RunId, discarded: u64 },
    Output,
    End,
}

/// What a kernel at its start needs next.
enum Readiness {
    Waiting,
    Rebind(u32),
    NoPid,
    Ready(String),
}

/// A directory the kernel reported (its own path syntax on this host), if it is valid;
/// otherwise unknown (host.md "Program-controlled text").
fn kernel_path(text: &str) -> Option<EnvPath> {
    let path = EnvPath::Host(PathBuf::from(text));
    path.validate().ok().map(|()| path)
}

/// The kernel's K-0 answer to `question` as the daemon gets it (host.md "Completion"): every
/// item replaces `replaced`, which must end the text before the cursor (otherwise the answer
/// carries no items). Items that are empty, too long, or have control characters are dropped;
/// beyond [`MAX_COMPLETION_ITEMS`] the list is cut and marked truncated.
fn kernel_reply(question: &Question, replaced: &str, items: Vec<String>) -> CompletionReply {
    let mut reply = CompletionReply {
        req: question.req,
        completions: Completions {
            items: Vec::new(),
            truncated: false,
            kernel: KernelCompletion::Answered,
        },
    };
    // At most the request's bound (256 KiB) when it ends the text before the cursor.
    let replace_before = u32::try_from(replaced.len()).ok();
    let Some(replace_before) = replace_before.filter(|_| question.before.ends_with(replaced))
    else {
        tracing::debug!("a completion answer that does not fit its question carries no items");
        return reply;
    };
    for text in items.into_iter().filter(|text| !text.is_empty()) {
        let item = CompletionItem {
            text,
            replace_before,
            replace_after: 0,
            display: None,
            description: None,
            kind: None,
            source: CompletionSource::Kernel,
        };
        if item.validate().is_err() {
            continue;
        }
        if reply.completions.items.len() == MAX_COMPLETION_ITEMS {
            reply.completions.truncated = true;
            break;
        }
        reply.completions.items.push(item);
    }
    reply
}

impl Full {
    fn new(init: Token, channel: KernelChannel, hello_timeout: Option<Duration>) -> Self {
        Self {
            init,
            rebind: channel.rebind,
            prompt: channel.prompt,
            prompt_seen: Vec::new(),
            phase: Phase::Starting,
            hello: None,
            capabilities: Vec::new(),
            hello_marker: false,
            ready: None,
            start: hello_timeout.map(Countdown::new),
            run: None,
            idle: None,
            warmed: false,
            asked: None,
            next_req: 1,
            closed: false,
        }
    }

    /// When the warm-up is due: once, to a kernel that completes, idle with nothing asked.
    fn warm_up_due(&self) -> Option<Duration> {
        let free = self.is_ready() && !self.closed && self.run.is_none() && self.asked.is_none();
        let since = self.idle.filter(|_| free && !self.warmed && self.completes())?;
        Some(since + WARM_UP_IDLE)
    }

    /// When the daemon's question stops waiting for the kernel.
    fn question_due(&self) -> Option<Duration> {
        let asked = self.asked.as_ref().filter(|asked| asked.question.is_some())?;
        Some(asked.since + COMPLETION_WAIT)
    }

    /// The kernel takes runs.
    pub(super) fn is_ready(&self) -> bool {
        self.phase == Phase::Ready
    }

    /// The run between its start and end markers.
    pub(super) fn live_run(&self) -> Option<RunId> {
        self.run.as_ref().filter(|run| run.started && run.end.is_none()).map(|run| run.id)
    }

    /// A run's end marker arrived and its `finished` has not.
    fn awaiting_finished(&self) -> bool {
        self.run.as_ref().is_some_and(|run| run.end.is_some() && run.finished.is_none())
    }

    /// Text was shown: a prompt marked while the kernel starts is no prompt once text follows
    /// its input marker (a profile that printed one, then asks something), so it is not kept.
    pub(super) fn text_shown(&mut self) {
        if self.prompt_seen.len() > 1 {
            self.prompt_seen.clear();
        }
    }

    /// The shell's prompt markers, for a kernel that has not started and whose shell continues
    /// at Prompt level without it.
    pub(super) fn prompt_fallback(&self) -> Option<PromptMarkers> {
        self.prompt.filter(|_| self.phase != Phase::Ready)
    }

    /// When the waits of this kernel end, while they count.
    pub(super) fn deadlines(&self) -> Vec<Option<Duration>> {
        let start = self.start.as_ref().filter(|_| self.phase != Phase::Ready);
        let start = start.and_then(Countdown::deadline);
        let finished = self.run.as_ref().filter(|_| self.awaiting_finished());
        let finished = finished.and_then(|run| run.wait.deadline());
        vec![start, finished, self.warm_up_due(), self.question_due()]
    }

    /// An interrupt for `run`. Before the run's start marker Ctrl-C is held (the kernel takes
    /// it as a key between runs, and type-ahead is discarded at the start).
    pub(super) fn interrupt(&mut self, run: RunId) -> InterruptFate {
        let Some(handed) = self.run.as_mut().filter(|handed| handed.id == run) else {
            return InterruptFate::Ignored;
        };
        if handed.end.is_some() {
            return InterruptFate::Ignored;
        }
        handed.interrupted = true;
        if handed.started {
            InterruptFate::Write
        } else if handed.unsent.is_some() {
            InterruptFate::Withdraw
        } else {
            handed.held.push(Held::Interrupt);
            InterruptFate::Held
        }
    }

    /// The account of Ctrl-C keys of the run in progress, if one has started.
    pub(super) fn ctrl_c(&mut self) -> Option<&mut CtrlC> {
        let run = self.run.as_mut().filter(|run| run.started && run.end.is_none())?;
        Some(&mut run.ctrl_c)
    }

    /// Whether the kernel answers `complete` (its `hello` capabilities).
    fn completes(&self) -> bool {
        self.capabilities.iter().any(|capability| capability == "complete")
    }

    /// A daemon's question that came on connection `epoch`: the K-0 `complete` line to send
    /// (sent at `since`), or the answer to give at once.
    fn ask(
        &mut self,
        query: CompletionQuery,
        epoch: u64,
        since: Duration,
    ) -> Result<Vec<u8>, CompletionReply> {
        let req = query.req;
        if self.closed || (self.is_ready() && !self.completes()) {
            return Err(CompletionReply::unavailable(req));
        }
        // Still starting, a run handed over (started or not, or its `ready` not back yet), or
        // another completion outstanding.
        let idle = self.idle.is_some() && self.run.is_none();
        if !self.is_ready() || !idle || self.asked.is_some() {
            return Err(CompletionReply::busy(req));
        }
        let CompletionQuery { text, .. } = query;
        let before = text.before.clone();
        let request = HostMessage::Complete { req: self.next_req, before, after: text.after };
        let line = request.encode().map_err(|_| CompletionReply::unavailable(req))?;
        let question = Question { req, epoch, before: text.before };
        self.asked = Some(Asked { req: self.next_req, since, question: Some(question) });
        self.next_req += 1;
        Ok(line.into_bytes())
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
                handed.held.push(Held::Input(event, credit));
                InputFate::Held
            }
            _ => InputFate::Dropped,
        }
    }

    /// The boundary `marker` makes, if it carries the right token at the right point; the
    /// state moves on with it.
    fn boundary(&mut self, marker: Marker) -> Option<Boundary> {
        match marker {
            Marker::Hello { token } => {
                let fits = self.phase == Phase::Starting && !self.hello_marker;
                if !(fits && token.matches(&self.init)) {
                    return None;
                }
                self.hello_marker = true;
                Some(Boundary::Hello)
            }
            Marker::Start { run_id, token, discarded } => {
                let run = self
                    .run
                    .as_mut()
                    .filter(|run| run.id == run_id && !run.started && token.matches(&run.token))?;
                run.started = true;
                Some(Boundary::Start { run: run_id, discarded })
            }
            Marker::Output { run_id, token } => {
                let run = self.run.as_mut().filter(|run| {
                    run.id == run_id
                        && run.started
                        && !run.output_marker
                        && run.end.is_none()
                        && token.matches(&run.token)
                })?;
                run.output_marker = true;
                Some(Boundary::Output)
            }
            Marker::End { run_id, token, exit } => {
                let run = self.run.as_mut().filter(|run| {
                    run.id == run_id
                        && run.started
                        && run.end.is_none()
                        && token.matches(&run.token)
                })?;
                run.end = Some(exit);
                run.wait = Countdown::new(FINISHED_WAIT);
                Some(Boundary::End)
            }
            // Prompt level's markers make no boundary of a Full-level kernel.
            Marker::Prompt { .. } | Marker::Input { .. } | Marker::Execute { .. } => None,
        }
    }

    fn readiness(&self) -> Readiness {
        if self.phase != Phase::Starting || !self.hello_marker {
            return Readiness::Waiting;
        }
        let (Some(pid), Some(cwd)) = (self.hello, self.ready.as_ref()) else {
            return Readiness::Waiting;
        };
        match (self.rebind, pid) {
            (false, _) => Readiness::Ready(cwd.clone()),
            (true, Some(pid)) => Readiness::Rebind(pid),
            (true, None) => Readiness::NoPid,
        }
    }

    /// Input and interrupts held until the run's start marker, in order.
    fn take_held(&mut self) -> Vec<Held> {
        self.run.as_mut().map(|run| std::mem::take(&mut run.held)).unwrap_or_default()
    }
}

impl<S: VtScreen> Engine<S> {
    /// The kernel was started with its channel: `init` with a fresh token.
    pub(super) fn start_full(&mut self, channel: KernelChannel) {
        let init = match Token::generate() {
            Ok(token) => token,
            Err(error) => {
                tracing::warn!(%error, "no token for the kernel's hello");
                self.fall_back("no random token");
                return;
            }
        };
        match (HostMessage::Init { token: init.clone() }).encode() {
            Ok(line) => self.actions.push_back(Action::Channel(line.into_bytes())),
            Err(_) => {
                self.fall_back("init could not be encoded");
                return;
            }
        }
        // A shell with Prompt level to fall back to gives up on its kernel too without a
        // fallback run: a kernel that cannot use its channel (ConstrainedLanguage) never says
        // hello, and its prompt alone no longer ends the wait.
        let fallback = self.fallback_run.is_some() || channel.prompt.is_some();
        let wait = fallback.then_some(self.hello_timeout);
        self.mode = Mode::Full(Box::new(Full::new(init, channel, wait)));
    }

    /// The integration did not start (spec §4.2; host.md "Fallback to Raw level"): the host
    /// closes the channel. A Full-level kernel whose shell marks its prompt without it
    /// continues at Prompt level; otherwise the session continues at Raw level as the launch's
    /// fallback run, which the host starts itself: `kernel_hello` Raw, then `run_started`. A
    /// launch without a fallback run never falls back to Raw level: the kernel stays without a
    /// level (its output stays start-up output) until the daemon ends it.
    pub(super) fn fall_back(&mut self, why: &'static str) {
        self.actions.push_back(Action::CloseChannel);
        if let Mode::Full(full) = &mut self.mode
            && let Some(markers) = full.prompt_fallback()
        {
            tracing::warn!(
                why,
                "the kernel's integration did not start; the session waits for the shell's prompt"
            );
            let seen = std::mem::take(&mut full.prompt_seen);
            self.start_prompt(markers, true);
            for marker in seen {
                self.prompt_marker(Some(marker));
            }
            return;
        }
        self.mode = Mode::Raw(None);
        let Some(run) = self.fallback_run else {
            tracing::warn!(
                why,
                "the kernel's integration did not start, and there is no fallback run"
            );
            return;
        };
        tracing::warn!(
            why,
            "the kernel's integration did not start; the session runs at Raw level"
        );
        let cwd = self.cwd.clone();
        self.push_event(&HostEvent::KernelHello { level: KernelLevel::Raw, cwd, wsl: None });
        self.start_fallback_run(run);
    }

    /// The kernel is ready at Full level in `cwd`, idle.
    fn kernel_ready(&mut self, cwd: &str) {
        let since = self.mono;
        if let Mode::Full(full) = &mut self.mode {
            full.idle = Some(since);
        }
        self.cwd = kernel_path(cwd);
        let cwd = self.cwd.clone();
        tracing::info!("the kernel is ready at Full level");
        self.push_event(&HostEvent::KernelHello { level: KernelLevel::Full, cwd, wsl: None });
    }

    /// Sends the throw-away completion of [`WARM_UP`] once it is due ([`WARM_UP_IDLE`]).
    fn warm_up(&mut self, now: Duration) {
        let Mode::Full(full) = &mut self.mode else { return };
        if full.warm_up_due().is_none_or(|due| now < due) {
            return;
        }
        full.warmed = true;
        let req = full.next_req;
        full.next_req += 1;
        let request = HostMessage::Complete { req, before: WARM_UP.into(), after: String::new() };
        if let Ok(line) = request.encode() {
            full.asked = Some(Asked { req, since: now, question: None });
            self.actions.push_back(Action::Channel(line.into_bytes()));
        }
    }

    /// A daemon's `complete` (host 1.1, spec §4.8): to the kernel if it is idle and free,
    /// otherwise answered at once (see the module documentation).
    pub(super) fn complete(&mut self, query: CompletionQuery) {
        let Some(epoch) = self.conn.as_ref().map(|conn| conn.epoch) else { return };
        let since = self.mono;
        let running = self.kernel == KernelPhase::Running;
        let asked = match &mut self.mode {
            Mode::Full(full) if running => full.ask(query, epoch, since),
            _ => Err(CompletionReply::unavailable(query.req)),
        };
        match asked {
            Ok(line) => self.actions.push_back(Action::Channel(line)),
            Err(reply) => self.answer(epoch, &reply),
        }
    }

    /// Sends `reply` on connection `epoch`, if it is still the current one (host.md
    /// "Completion": an answer to a question of an earlier connection is dropped).
    fn answer(&mut self, epoch: u64, reply: &CompletionReply) {
        match self.conn.as_mut() {
            Some(conn) if conn.epoch == epoch => {
                conn.control.push_back(unsequenced(HostBody::Completions(reply.into())));
            }
            _ => tracing::debug!("an answer to a question of an earlier connection was dropped"),
        }
    }

    /// The outstanding completion ends without the kernel's answer (the kernel started over,
    /// its channel ended, or it exited): its question, if still waiting, gets `reply`.
    fn completion_abandoned(&mut self, reply: fn(u64) -> CompletionReply) {
        let Mode::Full(full) = &mut self.mode else { return };
        let Some(asked) = full.asked.take() else { return };
        if let Some(question) = asked.question {
            self.answer(question.epoch, &reply(question.req));
        }
    }

    /// The kernel is done with its completion (it answered, or abandoned it): the run held
    /// behind it goes to the kernel now.
    fn completion_over(&mut self) {
        let Mode::Full(full) = &mut self.mode else { return };
        if let Some(line) = full.run.as_mut().and_then(|run| run.unsent.take()) {
            full.idle = None;
            self.actions.push_back(Action::Channel(line));
        }
    }

    /// An interrupt for the run held behind a completion (host.md "Completion"): Ctrl-C to the
    /// kernel, for the completion, and the run is withdrawn: it never goes to the kernel and
    /// ends `Interrupted` without starting.
    pub(super) fn withdraw(&mut self) {
        self.actions.push_back(Action::Interrupt);
        self.end_unstarted();
    }

    /// A daemon's question has waited [`COMPLETION_WAIT`]: it is answered `busy`. The kernel
    /// still works on it; its answer will be dropped by its request number.
    fn question_expired(&mut self, now: Duration) {
        let Mode::Full(full) = &mut self.mode else { return };
        if full.question_due().is_none_or(|due| now < due) {
            return;
        }
        let Some(question) = full.asked.as_mut().and_then(|asked| asked.question.take()) else {
            return;
        };
        tracing::debug!("the kernel did not answer a completion in time");
        self.answer(question.epoch, &CompletionReply::busy(question.req));
    }

    /// The handed run has not started and never will (withdrawn, or its channel ended): it
    /// ends `Interrupted` without starting, and the credit of input held for it is returned.
    fn end_unstarted(&mut self) {
        let Mode::Full(full) = &mut self.mode else { return };
        let Some(run) = full.run.take() else { return };
        for held in run.held {
            if let Held::Input(_, credit) = held {
                self.written(credit);
            }
        }
        self.never_started(run.id);
    }

    /// `run_finished` for a run that never started: `Interrupted`, in the directory last known.
    pub(super) fn never_started(&mut self, run: RunId) {
        self.handed.finished(run);
        let cwd = self.cwd.clone();
        self.push_event(&HostEvent::RunFinished {
            run,
            at: self.now,
            status: RunStatus::Interrupted,
            cwd,
            interactive: false,
        });
    }

    fn check_ready(&mut self) {
        let Mode::Full(full) = &mut self.mode else { return };
        match full.readiness() {
            Readiness::Waiting => {}
            Readiness::Rebind(pid) => {
                full.phase = Phase::Rebinding { sent: false };
                full.start = Some(Countdown::new(REBIND_TIMEOUT));
                self.actions.push_back(Action::Rebind { pid });
            }
            Readiness::NoPid => {
                self.fall_back("the kernel did not say its process id, so its channel cannot move");
            }
            Readiness::Ready(cwd) => {
                full.phase = Phase::Ready;
                self.kernel_ready(&cwd);
            }
        }
    }

    /// The second channel of [`Action::Rebind`] is in the kernel's process under these names:
    /// `rebind` goes out on the first channel, and nothing else until `rebound` (K-0).
    pub fn rebind_ready(&mut self, from_host: String, to_host: String) {
        let Mode::Full(full) = &mut self.mode else { return };
        if full.phase != (Phase::Rebinding { sent: false }) {
            return;
        }
        match (HostMessage::Rebind { from_host, to_host }).encode() {
            Ok(line) => {
                full.phase = Phase::Rebinding { sent: true };
                self.actions.push_back(Action::Channel(line.into_bytes()));
            }
            Err(_) => self.fall_back("rebind could not be encoded"),
        }
    }

    /// The second channel of [`Action::Rebind`] could not be made or handed over.
    pub fn rebind_failed(&mut self) {
        if let Mode::Full(full) = &self.mode
            && matches!(full.phase, Phase::Rebinding { .. })
        {
            self.fall_back("the kernel's channel could not be moved");
        }
    }

    /// The kernel channel ended (the driver's reader of the current channel reached its end).
    pub fn channel_closed(&mut self) {
        let Mode::Full(full) = &mut self.mode else { return };
        full.closed = true;
        if !full.is_ready() {
            self.fall_back("the kernel channel ended before the kernel was ready");
            return;
        }
        tracing::info!("the kernel channel ended; the kernel takes no further runs");
        let unstarted = full.run.as_ref().is_some_and(|run| !run.started);
        if full.awaiting_finished() {
            self.complete_run();
        }
        // No answer can travel any more, and a kernel without its channel starts no run.
        self.completion_abandoned(CompletionReply::unavailable);
        if unstarted {
            self.end_unstarted();
        }
    }

    /// One line from the kernel channel (K-0), without its LF; `Err` for a line longer than
    /// the limit, which the reader skipped. Unknown messages are ignored (K-0).
    pub fn channel_line(&mut self, line: Result<Vec<u8>, MessageError>) {
        let Mode::Full(full) = &mut self.mode else {
            tracing::trace!("a channel line while no Full-level kernel runs");
            return;
        };
        let message = match line.and_then(|line| ShellMessage::decode_bytes(&line)) {
            Ok(message) => message,
            Err(MessageError::Unknown) => return,
            Err(error) => {
                tracing::debug!(%error, "a channel line that is no message was ignored");
                return;
            }
        };
        match message {
            ShellMessage::Hello { protocol, level, pid, capabilities, .. } => {
                if full.phase != Phase::Starting || full.hello.is_some() {
                    tracing::debug!("a second hello was ignored");
                    return;
                }
                if protocol != PROTOCOL || level != KernelLevel::Full {
                    self.fall_back("the kernel does not speak K-0 at Full level");
                    return;
                }
                full.hello = Some(pid);
                full.capabilities = capabilities;
                self.check_ready();
            }
            ShellMessage::Ready { cwd } => {
                if full.phase == Phase::Starting && full.ready.is_none() {
                    full.ready = Some(cwd);
                    self.check_ready();
                    return;
                }
                self.cwd = kernel_path(&cwd);
                if !full.is_ready() {
                    return;
                }
                // A completion goes only to an idle kernel, which deals with it before any run
                // line sent after it: a `ready` while one is outstanding means that the kernel
                // started its loop over without answering (Ctrl-C stopped its completion code).
                if full.asked.is_some() {
                    tracing::debug!("the kernel abandoned its completion");
                    full.idle = Some(self.mono);
                    self.completion_abandoned(CompletionReply::busy);
                    self.completion_over();
                } else {
                    full.idle = Some(self.mono);
                }
            }
            ShellMessage::Rebound => {
                if full.phase == (Phase::Rebinding { sent: true }) {
                    full.phase = Phase::Ready;
                    let cwd = full.ready.clone().unwrap_or_default();
                    self.actions.push_back(Action::SwitchChannel);
                    self.kernel_ready(&cwd);
                }
            }
            ShellMessage::Finished { run_id, cwd, .. } => {
                let Some(run) = full.run.as_mut().filter(|run| run.id == run_id) else {
                    tracing::debug!("finished for a run that is not in progress was ignored");
                    return;
                };
                if run.finished.is_none() {
                    run.finished = Some(cwd);
                    if run.end.is_some() {
                        self.complete_run();
                        self.drain();
                    }
                }
            }
            ShellMessage::Completions { req, replaced, items } => {
                let Some(asked) = full.asked.take_if(|asked| asked.req == req) else {
                    tracing::debug!("completions for a request that is not outstanding");
                    return;
                };
                let ms = self.mono.saturating_sub(asked.since).as_millis();
                match asked.question {
                    None => tracing::info!(ms, "the kernel's completion system is warm"),
                    Some(question) => {
                        tracing::debug!(
                            ms,
                            items = items.len(),
                            "the kernel answered a completion"
                        );
                        let reply = kernel_reply(&question, &replaced, items);
                        self.answer(question.epoch, &reply);
                    }
                }
                self.completion_over();
            }
            ShellMessage::Completeness { .. } | ShellMessage::Prompt { .. } => {
                tracing::debug!("a reply to a request the host did not send was ignored");
            }
        }
    }

    /// `submit_run` for a Full-level kernel: K-0 `run` with the run's own token.
    pub(super) fn submit_full(&mut self, run: RunId, text: &str) -> Result<(), ProtocolError> {
        let Mode::Full(full) = &mut self.mode else {
            return Err(ProtocolError::Unexpected("submit_run without a kernel channel"));
        };
        if !full.is_ready() {
            return Err(ProtocolError::Unexpected("submit_run before the kernel is ready"));
        }
        match self.handed.submit(run) {
            Ok(Submission::Execute) => {}
            Ok(Submission::AlreadyHandedOver) => return Ok(()),
            Err(_) => {
                return Err(ProtocolError::Unexpected("submit_run while a run is in progress"));
            }
        }
        let token = Token::generate();
        let line = token.as_ref().ok().filter(|_| !full.closed).map(|token| {
            HostMessage::Run { run_id: run, token: token.clone(), text: text.to_owned() }.encode()
        });
        match (token, line) {
            (Ok(token), Some(Ok(line))) => {
                // While the kernel works on a completion the run waits in the host (handed over
                // all the same: `status` names it), so that an interrupt can still withdraw it.
                let line = line.into_bytes();
                let unsent = if full.asked.is_some() {
                    Some(line)
                } else {
                    full.idle = None;
                    self.actions.push_back(Action::Channel(line));
                    None
                };
                full.run = Some(Run {
                    id: run,
                    token,
                    started: false,
                    output_marker: false,
                    interrupted: false,
                    ctrl_c: CtrlC::default(),
                    held: Vec::new(),
                    end: None,
                    finished: None,
                    wait: Countdown::new(FINISHED_WAIT),
                    unsent,
                });
            }
            _ => {
                // No token, a text the channel cannot carry (NUL), or a channel that ended:
                // the run never starts.
                tracing::warn!(%run, "the run could not be handed to the kernel");
                self.never_started(run);
            }
        }
        Ok(())
    }

    /// An OSC 7711 at its position, for a Full-level kernel: a boundary if it carries the right
    /// token at the right point, otherwise removed (spec §4.3, §4.9). A prompt marker while the
    /// kernel starts, from a shell that marks its prompt when its kernel cannot run, changes
    /// nothing: it is kept, and only if the kernel then does not start (its channel ends, or the
    /// wait for it runs out) is that prompt replayed at Prompt level, so that a shell already
    /// waiting at it is not waited for again.
    pub(super) fn full_marker(&mut self, marker: Option<Marker>) {
        let Mode::Full(full) = &mut self.mode else { return };
        if full.phase == Phase::Starting && full.prompt.is_some() {
            match &marker {
                Some(prompt @ Marker::Prompt { .. }) => full.prompt_seen = vec![prompt.clone()],
                Some(input @ Marker::Input { .. }) if !full.prompt_seen.is_empty() => {
                    full.prompt_seen.push(input.clone());
                }
                _ => {}
            }
        }
        let boundary = marker.and_then(|marker| full.boundary(marker));
        match boundary {
            None => tracing::debug!("a kernel marker that is no boundary was removed"),
            Some(Boundary::Hello) => {
                // The start-up output ends here (spec §4.4 item 7).
                self.boundary(Sink::Background);
                self.check_ready();
            }
            Some(Boundary::Start { run, discarded }) => self.run_started(run, discarded),
            Some(Boundary::Output) => {
                // The shell's display of the command line is not output.
                drop(self.finish_screen());
                self.screen_dirty = true;
            }
            Some(Boundary::End) => self.run_ended(),
        }
    }

    fn run_started(&mut self, run: RunId, discarded: u64) {
        self.boundary(Sink::Run(run));
        self.screen_starts();
        let cwd = self.cwd.clone();
        let at = self.now;
        self.push_event(&HostEvent::RunStarted { run, at, cwd, type_ahead_discarded: discarded });
        let held = match &mut self.mode {
            Mode::Full(full) => full.take_held(),
            _ => Vec::new(),
        };
        // In the order they came: Ctrl-C goes through the same writer as the input around it
        // (the byte `Pty::interrupt` writes), so "Ctrl-C, then y and Enter" stays in order.
        for held in held {
            match held {
                Held::Input(event, credit) => self.write_input(&event, credit),
                Held::Interrupt => {
                    self.actions.push_back(Action::Write { bytes: vec![CTRL_C], credit: None });
                }
            }
        }
    }

    fn run_ended(&mut self) {
        if self.emulator.as_ref().is_some_and(|emulator| emulator.modes().alt_screen) {
            self.live.alternate = true;
        }
        self.boundary(Sink::Background);
        self.screen_ends();
        if let Mode::Full(full) = &self.mode
            && !full.awaiting_finished()
        {
            self.complete_run();
        }
    }

    /// `run_finished` for the run whose end marker arrived (or that the kernel's exit ended).
    fn complete_run(&mut self) {
        let now = self.mono;
        let Mode::Full(full) = &mut self.mode else { return };
        let Some(run) = full.run.take() else { return };
        let status = if run.interrupted || run.ctrl_c.ended_the_run(run.end.flatten(), now) {
            RunStatus::Interrupted
        } else {
            match run.end.flatten() {
                Some(code) => RunStatus::from_exit_code(code),
                None => RunStatus::Unknown,
            }
        };
        if let Some(cwd) = &run.finished {
            self.cwd = kernel_path(cwd);
        }
        self.handed.finished(run.id);
        let cwd = self.cwd.clone();
        let interactive = run.started && self.live.alternate;
        self.push_event(&HostEvent::RunFinished {
            run: run.id,
            at: self.now,
            status,
            cwd,
            interactive,
        });
    }

    /// The kernel exited: a run without its end marker ends `Interrupted`, exit unknown (spec
    /// §4.5 rule 3); input held for it is dropped.
    pub(super) fn end_full_run_at_exit(&mut self) {
        self.completion_abandoned(CompletionReply::unavailable);
        let Mode::Full(full) = &mut self.mode else { return };
        let Some(run) = full.run.as_mut() else { return };
        let held: Vec<WriteCredit> = run
            .held
            .drain(..)
            .filter_map(|held| match held {
                Held::Input(_, credit) => Some(credit),
                Held::Interrupt => None,
            })
            .collect();
        if run.end.is_none() {
            run.interrupted = true;
            run.end = Some(None);
        }
        for credit in held {
            self.written(credit);
        }
        self.complete_run();
    }

    /// A run's end marker arrived and its `finished` has not.
    pub(super) fn awaiting_finished(&self) -> bool {
        matches!(&self.mode, Mode::Full(full) if full.awaiting_finished())
    }

    /// The waits of a Full-level kernel: for its start, for a run's `finished`, for an answer
    /// to a daemon's question, and for the warm-up.
    pub(super) fn full_timers(&mut self, now: Duration, taking: bool) {
        self.question_expired(now);
        self.warm_up(now);
        let Mode::Full(full) = &mut self.mode else { return };
        let give_up = match (full.phase, full.start.as_mut()) {
            (Phase::Starting, Some(start)) => {
                start.update(now, taking);
                start.expired(now).then_some("no hello from the kernel in time")
            }
            (Phase::Rebinding { .. }, Some(start)) => {
                start.update(now, true);
                start.expired(now).then_some("the kernel did not move to its new channel")
            }
            (Phase::Starting | Phase::Rebinding { .. } | Phase::Ready, _) => None,
        };
        let mut late = false;
        if let Some(run) = full.run.as_mut()
            && run.end.is_some()
            && run.finished.is_none()
        {
            run.wait.update(now, true);
            late = run.wait.expired(now);
        }
        if let Some(why) = give_up {
            self.fall_back(why);
        }
        if late {
            tracing::debug!("the kernel's finished did not come; the run ends without it");
            self.complete_run();
        }
    }
}
