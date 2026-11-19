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
//! given up), or the hello is not K-0, or the channel cannot be moved or ends first, the host
//! closes its ends of the channel and the session continues at Raw level: `kernel_hello` says
//! Raw, and the daemon names the one live run with `submit_run`. A kernel that starts later
//! finds its channel closed.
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
//!   for the run (spec §4.4 item 5: the host decides, not the exit status), else the exit
//!   status of the end marker (`Unknown` without one).
//! * **The kernel exits** during a run: the run ends `Interrupted`, exit unknown (spec §4.5
//!   rule 3), unless its end marker had arrived.
//!
//! **Completion (spec §4.8).** Once ready, a kernel that answers `complete` gets one throw-away
//! request ([`WARM_UP`]), so that its shell loads its completion system before the user's first
//! Tab. The kernel answers one request at a time: a run submitted while a completion is
//! outstanding is handed over (`status` names it) but its `run` line waits in the host until
//! the answer comes.
//!
//! The channel's end is not the shell's exit (K-0): a kernel whose channel ended takes no
//! further runs, and the run in progress goes on until its end marker or the kernel's exit.

use std::path::PathBuf;
use std::time::Duration;

use console_domain::env::EnvPath;
use console_domain::ids::RunId;
use console_domain::input::InputEvent;
use console_domain::kernel::KernelLevel;
use console_domain::run::RunStatus;
use console_kernel::message::PROTOCOL;
use console_kernel::{HostMessage, Marker, MessageError, ShellMessage, Token};
use console_protocol::host::{HostEvent, Submission};
use console_terminal::VtScreen;

use super::{Action, Countdown, Engine, Mode, ProtocolError, Sink, WriteCredit};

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

/// The run handed to a Full-level kernel and not finished yet.
struct Run {
    id: RunId,
    token: Token,
    started: bool,
    /// The first output marker arrived.
    output_marker: bool,
    /// The host sent an interrupt for the run, or holds one until its start (spec §4.4 item 5).
    interrupted: bool,
    interrupt_held: bool,
    /// Live input that arrived before the start marker, with its credit.
    input: Vec<(InputEvent, WriteCredit)>,
    /// The end marker arrived, with the exit status it carries.
    end: Option<Option<i32>>,
    /// The kernel's `finished` arrived, with the directory after the run.
    finished: Option<String>,
    /// The wait for `finished` after the end marker.
    wait: Countdown,
    /// Its `run` line, while a completion keeps it in the host.
    unsent: Option<Vec<u8>>,
}

/// A completion request the kernel is working on (spec §4.8, K-0 `complete`). The kernel is
/// single-threaded: until it answers, a run waits in the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Asked {
    /// The K-0 request number.
    req: u64,
    /// When it was sent, on the driver's monotonic clock (as of the last tick).
    since: Duration,
}

/// The state of a Full-level kernel (see the module documentation).
pub(super) struct Full {
    init: Token,
    rebind: bool,
    phase: Phase,
    /// The `hello` message, with the kernel's process id if it gave one.
    hello: Option<Option<u32>>,
    /// The optional requests the kernel answers (from `hello`).
    capabilities: Vec<String>,
    hello_marker: bool,
    /// The directory of the first `ready`.
    ready: Option<String>,
    /// The wait for the kernel to become ready.
    start: Countdown,
    run: Option<Run>,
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
/// busy 28 s on an EC2 builder, holding the first run; this prefix 2.7 s, then 0.1 to 0.2 s).
pub(super) const WARM_UP: &str = "Get-ChildIt";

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

impl Full {
    fn new(init: Token, rebind: bool, hello_timeout: Duration) -> Self {
        Self {
            init,
            rebind,
            phase: Phase::Starting,
            hello: None,
            capabilities: Vec::new(),
            hello_marker: false,
            ready: None,
            start: Countdown::new(hello_timeout),
            run: None,
            asked: None,
            next_req: 1,
            closed: false,
        }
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

    /// When the waits of this kernel end, while they count.
    pub(super) fn deadlines(&self) -> Vec<Option<Duration>> {
        let start = (self.phase != Phase::Ready).then(|| self.start.deadline()).flatten();
        let finished = self.run.as_ref().filter(|_| self.awaiting_finished());
        vec![start, finished.and_then(|run| run.wait.deadline())]
    }

    /// An interrupt for `run`: whether to write Ctrl-C now. Before the run's start marker it is
    /// held (the kernel takes Ctrl-C as a key between runs, and type-ahead is discarded).
    pub(super) fn interrupt(&mut self, run: RunId) -> bool {
        let Some(handed) = self.run.as_mut().filter(|handed| handed.id == run) else {
            return false;
        };
        if handed.end.is_some() {
            return false;
        }
        handed.interrupted = true;
        if handed.started {
            true
        } else {
            handed.interrupt_held = true;
            false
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
                handed.input.push((event, credit));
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

    /// Input and an interrupt held until the run's start marker.
    fn take_held(&mut self) -> (Vec<(InputEvent, WriteCredit)>, bool) {
        match self.run.as_mut() {
            Some(run) => {
                let interrupt = std::mem::take(&mut run.interrupt_held);
                (std::mem::take(&mut run.input), interrupt)
            }
            None => (Vec::new(), false),
        }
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
        self.mode = Mode::Full(Box::new(Full::new(init, channel.rebind, self.hello_timeout)));
    }

    /// The integration did not start (spec §4.2): the host closes its ends of the channel and
    /// the session continues at Raw level; the daemon names its one live run.
    pub(super) fn fall_back(&mut self, why: &'static str) {
        tracing::warn!(
            why,
            "the kernel's integration did not start; the session runs at Raw level"
        );
        self.mode = Mode::Raw(None);
        self.actions.push_back(Action::CloseChannel);
        let cwd = self.cwd.clone();
        self.push_event(&HostEvent::KernelHello { level: KernelLevel::Raw, cwd });
    }

    /// The kernel is ready at Full level in `cwd`; its completion system is warmed.
    fn kernel_ready(&mut self, cwd: &str) {
        self.cwd = kernel_path(cwd);
        let cwd = self.cwd.clone();
        tracing::info!("the kernel is ready at Full level");
        self.push_event(&HostEvent::KernelHello { level: KernelLevel::Full, cwd });
        self.warm_up();
    }

    /// Sends the throw-away completion of [`WARM_UP`] to a kernel that answers `complete`.
    fn warm_up(&mut self) {
        let since = self.mono;
        let Mode::Full(full) = &mut self.mode else { return };
        if full.closed || !full.capabilities.iter().any(|capability| capability == "complete") {
            return;
        }
        let req = full.next_req;
        full.next_req += 1;
        let request = HostMessage::Complete { req, before: WARM_UP.into(), after: String::new() };
        if let Ok(line) = request.encode() {
            full.asked = Some(Asked { req, since });
            self.actions.push_back(Action::Channel(line.into_bytes()));
        }
    }

    fn check_ready(&mut self) {
        let Mode::Full(full) = &mut self.mode else { return };
        match full.readiness() {
            Readiness::Waiting => {}
            Readiness::Rebind(pid) => {
                full.phase = Phase::Rebinding { sent: false };
                full.start = Countdown::new(REBIND_TIMEOUT);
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
        if full.awaiting_finished() {
            self.complete_run();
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
                } else {
                    self.cwd = kernel_path(&cwd);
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
            ShellMessage::Completions { req, .. } => {
                let Some(asked) = full.asked.filter(|asked| asked.req == req) else {
                    tracing::debug!("completions for a request that is not outstanding");
                    return;
                };
                full.asked = None;
                let took = self.mono.saturating_sub(asked.since);
                tracing::info!(ms = took.as_millis(), "the kernel's completion system is warm");
                // The run that waited for the kernel goes out now.
                if let Some(line) = full.run.as_mut().and_then(|run| run.unsent.take()) {
                    self.actions.push_back(Action::Channel(line));
                }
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
                // The kernel answers one request at a time: while it works on a completion, the
                // run waits here (it is handed over all the same: `status` names it).
                let line = line.into_bytes();
                let unsent = if full.asked.is_some() {
                    Some(line)
                } else {
                    self.actions.push_back(Action::Channel(line));
                    None
                };
                full.run = Some(Run {
                    id: run,
                    token,
                    started: false,
                    output_marker: false,
                    interrupted: false,
                    interrupt_held: false,
                    input: Vec::new(),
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
        }
        Ok(())
    }

    /// An OSC 7711 at its position: a boundary if it carries the right token at the right
    /// point, otherwise removed (spec §4.3, §4.9).
    pub(super) fn kernel_marker(&mut self, payload: &str) {
        let boundary = match &mut self.mode {
            Mode::Full(full) => Marker::parse_payload(payload.as_bytes())
                .ok()
                .and_then(|marker| full.boundary(marker)),
            _ => None,
        };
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
        tracing::debug!(%run, discarded, "a run started");
        let cwd = self.cwd.clone();
        self.push_event(&HostEvent::RunStarted { run, at: self.now, cwd });
        let (input, interrupt) = match &mut self.mode {
            Mode::Full(full) => full.take_held(),
            _ => (Vec::new(), false),
        };
        for (event, credit) in input {
            self.write_input(&event, credit);
        }
        if interrupt {
            self.actions.push_back(Action::Interrupt);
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
        let Mode::Full(full) = &mut self.mode else { return };
        let Some(run) = full.run.take() else { return };
        let status = if run.interrupted {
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
        let Mode::Full(full) = &mut self.mode else { return };
        let Some(run) = full.run.as_mut() else { return };
        let held: Vec<WriteCredit> = run.input.drain(..).map(|(_, credit)| credit).collect();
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

    /// The waits of a Full-level kernel: for its start, and for a run's `finished`.
    pub(super) fn full_timers(&mut self, now: Duration, taking: bool) {
        let Mode::Full(full) = &mut self.mode else { return };
        let give_up = match full.phase {
            Phase::Starting => {
                full.start.update(now, taking);
                full.start.expired(now).then_some("no hello from the kernel in time")
            }
            Phase::Rebinding { .. } => {
                full.start.update(now, true);
                full.start.expired(now).then_some("the kernel did not move to its new channel")
            }
            Phase::Ready => None,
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
