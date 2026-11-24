//! Clients in processes of their own (spec §3.10 invariant, §7.5, §15.1 "Session host and
//! multiplexer: attach/detach, simultaneous input, GUI hard kill").
//!
//! A [`ClientScript`] is a short list of [`Step`]s. [`DaemonHarness::client_process`] starts
//! the `it-client` executable with the script on its command line; the executable runs
//! [`helper_main`], which follows the script and reports every step on standard output as a
//! line that starts with [`MARK`]. The test reads those lines through [`ClientProcess`].
//!
//! Every helper process is bounded twice: its [`ClientProcess`] kills and reaps it through
//! the `Child` handle on drop, and the helper ends itself when its lifetime
//! ([`ClientScript::lifetime`]) is over, so a test process that was itself killed cannot
//! leave one running.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use console_client::{Autostart, Client, ClientError, ClientEvent, ClientOptions};
use console_protocol::Channel;
use console_protocol::client::{CLIENT_SUPPORTED, pb};
use console_protocol::common::ErrorCode;
use console_protocol::common::handshake::ClientKind;

use crate::harness::{
    AUTOSTART_CONNECT_TIMEOUT, DaemonHarness, SAFETY_IDLE_EXIT_SECS, STEP, breakaway_refused,
    helper_program, hex, sweep_leftovers, wait_until,
};
use crate::os;
use crate::raw::{RawClient, encode_frames, status_request};

/// Marks a line a helper process writes for its parent.
pub const MARK: &str = "@@ ";

/// The helper's exit code when a step failed.
pub const EXIT_VIOLATION: i32 = 5;
/// The helper's exit code when its lifetime ran out.
pub const EXIT_EXPIRED: i32 = 3;
/// The helper's exit code for an unusable command line.
pub const EXIT_USAGE: i32 = 2;

/// One thing a helper client does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Wait for a line on standard input ([`ClientProcess::go`]) before going on. Lets the
    /// test put the process into a job object, or line several processes up, first.
    Gate,
    /// Connect and shake hands, starting the daemon if the script allows it. Reports
    /// `connected instance=<hex> spawned=<pid|none> method=<method|none> ms=<n>`, or
    /// `refused <error>` before the step fails when the start was refused because a job of
    /// the helper forbids breakaway (spec §6.8).
    Connect,
    /// Ask the daemon for its status `count` times. Reports
    /// `status n=<count> clients=<n> instance=<hex>` from the last answer.
    Status {
        /// How many requests to send.
        count: u32,
    },
    /// Wait until the connection ends, and report `disconnected reason=<text>`.
    Watch,
    /// Ask for the status again and again until the connection ends: a client that always
    /// has a request in flight. Reports `flooding` after the first answer and `disconnected`
    /// at the end.
    Flood,
    /// `count` times: connect, shake hands, ask for the status, disconnect. Reports
    /// `cycled n=<count> refused=<n> ms=<n>`; `refused` counts connections the daemon turned
    /// away with `QUOTA_EXCEEDED`.
    Cycle {
        /// How many cycles.
        count: u32,
    },
    /// On a raw connection: shake hands, write `count` status requests in one write without
    /// reading a single answer, report `pipelined n=<count>`, and exit at once with code 0: a
    /// client that leaves in good order while its requests are in flight.
    RawPipeline {
        /// How many requests to leave behind.
        count: u32,
    },
    /// On a raw connection: send the handshake and more status requests than the daemon's
    /// queue holds, report `unread`, and never read a byte until the process is killed or
    /// expires.
    RawUnread,
    /// `rounds` times: connect and send something that is not the protocol (bytes that are
    /// no message, a header that announces 4 GiB, noise after a handshake, a request without
    /// a body), then read until the daemon closes the connection. Reports
    /// `garbage done=<rounds> closed=<n>`.
    Garbage {
        /// How many offending connections to make.
        rounds: u32,
    },
}

impl Step {
    /// The step as one command-line argument.
    #[must_use]
    pub fn to_arg(&self) -> String {
        match self {
            Step::Gate => "gate".to_owned(),
            Step::Connect => "connect".to_owned(),
            Step::Status { count } => format!("status:{count}"),
            Step::Watch => "watch".to_owned(),
            Step::Flood => "flood".to_owned(),
            Step::Cycle { count } => format!("cycle:{count}"),
            Step::RawPipeline { count } => format!("raw-pipeline:{count}"),
            Step::RawUnread => "raw-unread".to_owned(),
            Step::Garbage { rounds } => format!("garbage:{rounds}"),
        }
    }

    /// Parses what [`Step::to_arg`] wrote.
    pub fn from_arg(arg: &str) -> anyhow::Result<Step> {
        fn number<T: FromStr>(text: Option<&str>, arg: &str) -> anyhow::Result<T> {
            text.and_then(|text| text.parse().ok())
                .ok_or_else(|| anyhow!("step {arg:?} needs a number"))
        }
        let mut parts = arg.split(':');
        let name = parts.next().unwrap_or_default();
        let step = match name {
            "gate" => Step::Gate,
            "connect" => Step::Connect,
            "status" => Step::Status { count: number(parts.next(), arg)? },
            "watch" => Step::Watch,
            "flood" => Step::Flood,
            "cycle" => Step::Cycle { count: number(parts.next(), arg)? },
            "raw-pipeline" => Step::RawPipeline { count: number(parts.next(), arg)? },
            "raw-unread" => Step::RawUnread,
            "garbage" => Step::Garbage { rounds: number(parts.next(), arg)? },
            _ => bail!("unknown step {arg:?}"),
        };
        ensure!(parts.next().is_none(), "step {arg:?} has too many parts");
        Ok(step)
    }
}

/// What a helper client process does, in order. After the last step it disconnects, reports
/// `bye`, and exits with code 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientScript {
    steps: Vec<Step>,
    autostart: bool,
    own_group: bool,
    lifetime: Duration,
}

impl Default for ClientScript {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientScript {
    /// An empty script for a client that never starts a daemon and lives at most 90 s.
    #[must_use]
    pub fn new() -> ClientScript {
        ClientScript {
            steps: Vec::new(),
            autostart: false,
            own_group: false,
            lifetime: Duration::from_secs(90),
        }
    }

    /// Appends a step.
    #[must_use]
    pub fn step(mut self, step: Step) -> ClientScript {
        self.steps.push(step);
        self
    }

    /// Appends [`Step::Gate`].
    #[must_use]
    pub fn gate(self) -> ClientScript {
        self.step(Step::Gate)
    }

    /// Appends [`Step::Connect`].
    #[must_use]
    pub fn connect(self) -> ClientScript {
        self.step(Step::Connect)
    }

    /// Appends [`Step::Status`].
    #[must_use]
    pub fn status(self, count: u32) -> ClientScript {
        self.step(Step::Status { count })
    }

    /// Appends [`Step::Watch`].
    #[must_use]
    pub fn watch(self) -> ClientScript {
        self.step(Step::Watch)
    }

    /// The client may start the daemon when none serves the channel (spec §6.8), with the
    /// harness's daemon binary, data directory, and idle exit time.
    #[must_use]
    pub fn autostart(mut self) -> ClientScript {
        self.autostart = true;
        self
    }

    /// The helper leads a process group of its own (Unix), so the test can end it and
    /// everything it started with one signal.
    #[must_use]
    pub fn own_group(mut self) -> ClientScript {
        self.own_group = true;
        self
    }

    /// The process ends itself after this long, whatever it is doing.
    #[must_use]
    pub fn lifetime(mut self, lifetime: Duration) -> ClientScript {
        self.lifetime = lifetime;
        self
    }

    /// The steps.
    #[must_use]
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }
}

// --- the test's side -----------------------------------------------------------------------------

/// One report line of a helper process: `<kind> key=value ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// The first word: which step reports.
    pub kind: String,
    /// The rest of the line.
    pub text: String,
}

impl Line {
    /// Parses one line of a helper's standard output. `None` for a line without [`MARK`].
    #[must_use]
    pub fn parse(line: &str) -> Option<Line> {
        let rest = line.strip_prefix(MARK)?;
        let (kind, text) = rest.split_once(' ').unwrap_or((rest, ""));
        Some(Line { kind: kind.to_owned(), text: text.trim_end().to_owned() })
    }

    /// The value of `key=value` in the line.
    #[must_use]
    pub fn field(&self, key: &str) -> Option<&str> {
        self.text.split_whitespace().find_map(|token| token.strip_prefix(key)?.strip_prefix('='))
    }

    /// The value of `key=value` as a number.
    pub fn num(&self, key: &str) -> anyhow::Result<u64> {
        self.field(key)
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| anyhow!("no number {key}= in the line {:?} {:?}", self.kind, self.text))
    }
}

/// A helper client process that the test owns. Dropping it kills and reaps the process
/// through the handle the test got when it spawned it.
#[derive(Debug)]
pub struct ClientProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    /// The helper's report lines; closed at the end of its standard output.
    lines: Receiver<Line>,
    stderr_path: PathBuf,
    /// The last lines read, for failure messages.
    recent: Vec<String>,
    reaped: Option<ExitStatus>,
}

impl ClientProcess {
    pub(crate) fn spawn(
        harness: &DaemonHarness,
        script: &ClientScript,
    ) -> anyhow::Result<ClientProcess> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let stderr_path = harness.data_dir().join(format!("client-{n}.stderr.txt"));
        let stderr =
            File::create(&stderr_path).with_context(|| stderr_path.display().to_string())?;

        let mut command = Command::new(helper_program()?);
        command
            .arg("--channel")
            .arg(harness.channel().as_str())
            .arg("--data-dir")
            .arg(harness.data_dir())
            .arg("--daemon")
            .arg(harness.daemon_program())
            .arg("--idle-exit-secs")
            .arg(harness.idle_exit_secs().to_string())
            .arg("--lifetime-secs")
            .arg(script.lifetime.as_secs().max(1).to_string());
        if script.autostart {
            ensure!(
                harness.autostarts(),
                "a script with autostart needs a harness with autostart, which stops the daemon"
            );
            command.arg("--autostart");
        }
        command.arg("--").args(script.steps.iter().map(Step::to_arg));
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(stderr);
        os::quiet(&mut command);
        if script.own_group {
            os::own_group(&mut command);
        }

        let mut child = command.spawn().context("start the helper client")?;
        let stdout = child.stdout.take();
        let stdin = child.stdin.take();
        let (sender, lines) = mpsc::channel();
        // The guard exists before anything else can fail.
        let process =
            ClientProcess { child, stdin, lines, stderr_path, recent: Vec::new(), reaped: None };
        let stdout = stdout.context("the helper's standard output is not a pipe")?;
        std::thread::Builder::new().name("helper-output".to_owned()).spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(line) = Line::parse(&line)
                    && sender.send(line).is_err()
                {
                    break;
                }
            }
        })?;
        Ok(process)
    }

    /// The helper's process ID.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The handle to the helper process, for putting it into a job object or signalling its
    /// process group.
    #[must_use]
    pub fn child(&self) -> &Child {
        &self.child
    }

    /// Opens the helper's [`Step::Gate`].
    pub fn go(&mut self) -> anyhow::Result<()> {
        let stdin = self.stdin.as_mut().context("the helper's standard input is closed")?;
        stdin.write_all(b"go\n").and_then(|()| stdin.flush()).context("open the helper's gate")
    }

    fn remember(&mut self, line: &Line) {
        if self.recent.len() == 20 {
            self.recent.remove(0);
        }
        self.recent.push(format!("{} {}", line.kind, line.text));
    }

    /// Everything known about the helper, for a failure message.
    fn diagnosis(&mut self) -> String {
        let status = match self.child.try_wait() {
            Ok(Some(status)) => format!("exited with {status}"),
            Ok(None) => "still running".to_owned(),
            Err(error) => format!("unknown state: {error}"),
        };
        let stderr = std::fs::read(&self.stderr_path)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let mut text = format!("helper process {}: {status}", self.child.id());
        let _ = write!(text, "\n  last report lines: {:?}", self.recent);
        if !stderr.trim().is_empty() {
            let _ = write!(text, "\n  standard error:\n{}", stderr.trim_end());
        }
        text
    }

    /// The next report line. `Ok(None)` at the end of the helper's output.
    pub fn next_line(&mut self, timeout: Duration) -> anyhow::Result<Option<Line>> {
        match self.lines.recv_timeout(timeout) {
            Ok(line) => {
                self.remember(&line);
                Ok(Some(line))
            }
            Err(RecvTimeoutError::Disconnected) => Ok(None),
            Err(RecvTimeoutError::Timeout) => {
                bail!("the helper reported nothing within {timeout:?}\n{}", self.diagnosis())
            }
        }
    }

    /// The next report line of `kind`, skipping lines of other kinds. A `violation` or
    /// `expired` report, the end of the output, and a silence of `timeout` are errors.
    pub fn expect(&mut self, kind: &str, timeout: Duration) -> anyhow::Result<Line> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.next_line(left).with_context(|| format!("waiting for {kind:?}"))? {
                Some(line) if line.kind == kind => return Ok(line),
                Some(line) if line.kind == "violation" || line.kind == "expired" => {
                    bail!(
                        "the helper reported {} {:?} instead of {kind:?}\n{}",
                        line.kind,
                        line.text,
                        self.diagnosis()
                    )
                }
                Some(_) => {}
                None => {
                    // Let the exit status settle for the message.
                    let _ = self.wait_exit(Duration::from_secs(2));
                    bail!("the helper's output ended before {kind:?}\n{}", self.diagnosis())
                }
            }
        }
    }

    /// Looks, without waiting, through the report lines that have arrived for one of `kind`.
    /// A `violation` or `expired` report is an error.
    pub fn poll(&mut self, kind: &str) -> anyhow::Result<Option<Line>> {
        while let Ok(line) = self.lines.try_recv() {
            self.remember(&line);
            if line.kind == kind {
                return Ok(Some(line));
            }
            if line.kind == "violation" || line.kind == "expired" {
                bail!(
                    "the helper reported {} {:?} instead of {kind:?}\n{}",
                    line.kind,
                    line.text,
                    self.diagnosis()
                );
            }
        }
        Ok(None)
    }

    /// Reads to the end of the helper's output and returns every remaining report line.
    /// The output ends when the process is gone.
    pub fn rest(&mut self, timeout: Duration) -> anyhow::Result<Vec<Line>> {
        let deadline = Instant::now() + timeout;
        let mut lines = Vec::new();
        while let Some(line) = self.next_line(deadline.saturating_duration_since(Instant::now()))? {
            lines.push(line);
        }
        Ok(lines)
    }

    /// Waits for the helper to exit by itself. `None` on timeout.
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        if self.reaped.is_none() {
            let child = &mut self.child;
            let mut status = None;
            wait_until(timeout, || {
                status = child.try_wait().ok().flatten();
                status.is_some()
            });
            self.reaped = status;
        }
        self.reaped
    }

    /// Waits for the helper to finish its script and requires exit code 0.
    pub fn finish(&mut self) -> anyhow::Result<()> {
        self.expect("bye", STEP)?;
        match self.wait_exit(STEP) {
            Some(status) if status.success() => Ok(()),
            other => bail!("the helper did not exit cleanly: {other:?}\n{}", self.diagnosis()),
        }
    }

    /// Hard-kills the helper (`TerminateProcess` / `SIGKILL`) through its `Child` handle and
    /// reaps it: the client gets no chance to say goodbye.
    pub fn kill(&mut self) -> anyhow::Result<()> {
        if self.reaped.is_none() {
            self.child.kill().context("kill the helper")?;
            self.reaped = Some(self.child.wait().context("reap the helper")?);
        }
        Ok(())
    }
}

impl Drop for ClientProcess {
    fn drop(&mut self) {
        if self.reaped.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// --- the helper's side ---------------------------------------------------------------------------

fn say(kind: &str, text: &str) {
    // Standard output is line-buffered: the line is on its way when this returns.
    println!("{MARK}{kind} {text}");
}

/// The command line of one helper run.
#[derive(Debug)]
struct Invocation {
    options: ClientOptions,
    lifetime: Duration,
    steps: Vec<Step>,
}

impl Invocation {
    fn parse(args: &[String]) -> anyhow::Result<Invocation> {
        let mut channel: Option<Channel> = None;
        let mut data_dir: Option<PathBuf> = None;
        let mut daemon: Option<PathBuf> = None;
        let mut idle_exit_secs = String::from("20");
        let mut lifetime = Duration::from_secs(90);
        let mut autostart = false;
        let mut steps = Vec::new();
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            let mut value = || rest.next().ok_or_else(|| anyhow!("{arg} needs a value"));
            match arg.as_str() {
                "--channel" => channel = Some(value()?.parse().context("--channel")?),
                "--data-dir" => data_dir = Some(value()?.into()),
                "--daemon" => daemon = Some(value()?.into()),
                "--idle-exit-secs" => idle_exit_secs = value()?.clone(),
                "--lifetime-secs" => {
                    lifetime = Duration::from_secs(value()?.parse().context("--lifetime-secs")?);
                }
                "--autostart" => autostart = true,
                "--" => {
                    for step in rest.by_ref() {
                        steps.push(Step::from_arg(step)?);
                    }
                }
                other => bail!("unknown argument {other:?}"),
            }
        }
        let channel = channel.context("--channel is required")?;
        let mut options = ClientOptions::new(channel, ClientKind::Cli);
        if autostart {
            options.autostart = Autostart::IfAbsent {
                daemon_program: daemon.context("--autostart needs --daemon")?,
                data_dir: Some(data_dir.context("--autostart needs --data-dir")?),
                daemon_args: vec![
                    "--idle-exit-secs".into(),
                    idle_exit_secs.into(),
                    "--log-level".into(),
                    "debug".into(),
                ],
            };
            options.connect_timeout = AUTOSTART_CONNECT_TIMEOUT;
        }
        Ok(Invocation { options, lifetime, steps })
    }
}

/// What a helper keeps between steps.
struct State {
    options: ClientOptions,
    client: Option<Client>,
}

impl State {
    fn client(&self) -> anyhow::Result<&Client> {
        self.client.as_ref().context("the script must connect first")
    }

    fn run(&mut self, step: Step) -> anyhow::Result<()> {
        match step {
            Step::Gate => {
                let mut line = String::new();
                let read = std::io::stdin().lock().read_line(&mut line).context("read the gate")?;
                ensure!(read > 0, "standard input ended before the gate was opened");
            }
            Step::Connect => {
                let begun = Instant::now();
                let client = Client::connect(&self.options).map_err(anyhow::Error::from);
                if let Err(error) = &client
                    && breakaway_refused(error)
                {
                    say("refused", &format!("{error}").replace(['\r', '\n'], " "));
                }
                let client = client.context("connect")?;
                let ms = begun.elapsed().as_millis();
                let (spawned, method) = client.spawned().map_or_else(
                    || ("none".to_owned(), "none".to_owned()),
                    |spawned| (spawned.pid.to_string(), spawned.method.to_string()),
                );
                let instance = hex(&client.daemon().instance.to_bytes());
                say(
                    "connected",
                    &format!("instance={instance} spawned={spawned} method={method} ms={ms}"),
                );
                self.client = Some(client);
            }
            Step::Status { count } => {
                let client = self.client()?;
                let mut last = None;
                for _ in 0..count {
                    last = Some(client.daemon_status().context("status")?);
                }
                let last = last.context("status:0 asks nothing")?;
                say(
                    "status",
                    &format!(
                        "n={count} clients={} instance={}",
                        last.clients,
                        hex(&last.instance_id)
                    ),
                );
            }
            Step::Watch => {
                let events = self.client()?.events();
                match events.recv() {
                    Ok(ClientEvent::Disconnected(reason)) => {
                        say("disconnected", &format!("reason={reason:?}"));
                    }
                    // No stream message is expected from a daemon this client did not
                    // subscribe to anything at.
                    Ok(ClientEvent::Stream(body)) => {
                        bail!("an unexpected stream message {body:?}")
                    }
                    Err(_) => bail!("the event receiver fell behind and was closed"),
                }
            }
            Step::Flood => {
                let client = self.client()?;
                client.daemon_status().context("the first status")?;
                say("flooding", "");
                loop {
                    match client.daemon_status() {
                        Ok(_) => {}
                        Err(ClientError::Disconnected) => break,
                        Err(error) => return Err(error).context("status"),
                    }
                }
                say("disconnected", "reason=request-failed");
            }
            Step::Cycle { count } => {
                let mut options = self.options.clone();
                options.autostart = Autostart::Never;
                let begun = Instant::now();
                let mut refused = 0u32;
                for cycle in 0..count {
                    let client = match Client::connect(&options) {
                        Ok(client) => client,
                        // The documented limit (`Limits::max_connections`).
                        Err(error) if error.code() == Some(ErrorCode::QuotaExceeded) => {
                            refused += 1;
                            continue;
                        }
                        Err(error) => {
                            return Err(error).with_context(|| format!("connect in cycle {cycle}"));
                        }
                    };
                    client.daemon_status().with_context(|| format!("status in cycle {cycle}"))?;
                }
                let ms = begun.elapsed().as_millis();
                say("cycled", &format!("n={count} refused={refused} ms={ms}"));
            }
            Step::RawPipeline { count } => {
                let mut raw = RawClient::connect(&self.options.channel)?;
                raw.handshake(CLIENT_SUPPORTED)?;
                let first = raw.next_request_id();
                let frames = (0..u64::from(count)).map(|i| status_request(first + i));
                raw.write_bytes(&encode_frames(frames)?)?;
                say("pipelined", &format!("n={count}"));
                // Leave in good order, with every request still in flight.
                std::process::exit(0);
            }
            Step::RawUnread => {
                let mut raw = RawClient::connect_unread(&self.options.channel)?;
                raw.send_hello(CLIENT_SUPPORTED)?;
                // More than the pipe and the daemon's queue hold together: the write blocks
                // once the daemon holds this client's requests back.
                let first = raw.next_request_id();
                let frames = (0..60_000u64).map(|i| status_request(first + i));
                let bytes = encode_frames(frames)?;
                let mut stream = raw.clone_stream()?;
                std::thread::spawn(move || stream.write_all(&bytes));
                say("unread", "");
                // Holds the connection and reads nothing until the process is killed or its
                // lifetime ends.
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            Step::Garbage { rounds } => {
                let mut closed = 0u32;
                for round in 0..rounds {
                    let mut raw = RawClient::connect(&self.options.channel)?;
                    match round % 4 {
                        // A valid length, then bytes that are no message.
                        0 => raw.write_bytes(&[0, 0, 0, 2, 0x12, 0x7F])?,
                        // A header that announces 4 GiB.
                        1 => raw.write_bytes(&[0xFF; 4])?,
                        // Noise after a good handshake. Its first four bytes announce a
                        // frame beyond the limit, so the daemon answers at once.
                        2 => {
                            raw.handshake(CLIENT_SUPPORTED)?;
                            let noise: Vec<u8> = (0..4096u32)
                                .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
                                .collect();
                            raw.write_bytes(&noise)?;
                        }
                        // A request without a body after a good handshake.
                        _ => {
                            raw.handshake(CLIENT_SUPPORTED)?;
                            let frame = pb::ClientMessage {
                                request_id: 7,
                                operation_id: Vec::new(),
                                body: None,
                            };
                            raw.write_bytes(&encode_frames([frame])?)?;
                        }
                    }
                    let frames = raw
                        .frames_until_closed(STEP)
                        .with_context(|| format!("garbage round {round}"))?;
                    let typed = frames.iter().any(|frame| {
                        matches!(frame.body, Some(pb::server_message::Body::Error(_)))
                    });
                    ensure!(typed, "garbage round {round}: closed without a typed error");
                    closed += 1;
                }
                say("garbage", &format!("done={rounds} closed={closed}"));
            }
        }
        Ok(())
    }
}

/// `it-client leak <data-dir>`: plays a test process that is killed before it could stop the
/// daemon it autostarted. It creates a harness of its own in the caller's directory, connects
/// (which starts the daemon, detached), reports `leaked channel=<name> instance=<hex>`, and
/// then waits to be killed. When the start is refused because a job of this process forbids
/// breakaway (spec §6.8), it reports `refused <error>` instead and exits.
///
/// The data directory belongs to the caller, which removes it: this process dies without
/// tidying up, by design. The daemon it leaves behind runs with the harness's short idle
/// exit, so it leaves by itself even if nobody sweeps it. The process ends itself after 60 s.
fn leak(data_dir: Option<&String>) -> i32 {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(60));
        // Without unwinding: a harness that is dropped would stop the daemon.
        std::process::exit(EXIT_EXPIRED);
    });
    let run = || -> anyhow::Result<()> {
        let data_dir = data_dir.context("leak needs the data directory as its argument")?;
        let harness =
            DaemonHarness::autostart_in("leak", SAFETY_IDLE_EXIT_SECS, Path::new(data_dir))?;
        let client = harness.client(ClientKind::Cli)?;
        let instance = hex(&client.daemon().instance.to_bytes());
        say("leaked", &format!("channel={} instance={instance}", harness.channel()));
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    };
    match run() {
        Ok(()) => 0,
        Err(error) if breakaway_refused(&error) => {
            say("refused", &error.root_cause().to_string().replace(['\r', '\n'], " "));
            EXIT_VIOLATION
        }
        Err(error) => {
            eprintln!("it-client: leak failed: {error:#}");
            say("violation", &format!("step=leak {error:#}").replace(['\r', '\n'], " "));
            EXIT_VIOLATION
        }
    }
}

/// The longest a kernel role runs before it ends itself, so that a kernel a failed test left
/// behind does not run for ever.
pub const KERNEL_LIFETIME: Duration = Duration::from_secs(300);

/// `it-client kernel <role> ...`: plays a Raw-level kernel that a session host starts (spec
/// §4.2 "Raw: any other program used as a kernel").
///
/// * `print <count> <exit code>` — prints `line 0` … `line <count - 1>`, then exits with the
///   code;
/// * `wait` — prints `ready`, then waits until it is ended (by its terminal's end, a
///   signal, or Ctrl-C), at most [`KERNEL_LIFETIME`];
/// * `echo` — prints `ready`, then `echo: <line>` for every line it reads, until it reads
///   `quit` (at most [`KERNEL_LIFETIME`]);
/// * `print-gated <count> <file> <exit code> [<before>]` — prints the first `<before>` (by
///   default half) of `line 0` … `line <count - 1>`, waits until `<file>` exists (at most
///   [`KERNEL_LIFETIME`]), prints the rest, then exits with the code.
fn kernel(args: &[String]) -> i32 {
    use std::io::{BufRead as _, Write as _};
    let mut out = std::io::stdout().lock();
    match args.first().map(String::as_str) {
        Some("echo") => {
            std::thread::spawn(|| {
                std::thread::sleep(KERNEL_LIFETIME);
                std::process::exit(0);
            });
            if writeln!(out, "ready").and_then(|()| out.flush()).is_err() {
                return 1;
            }
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { return 1 };
                let line = line.trim();
                if line == "quit" {
                    return 0;
                }
                if writeln!(out, "echo: {line}").and_then(|()| out.flush()).is_err() {
                    return 1;
                }
            }
            0
        }
        // OSC 52 writes: `w <text>` writes `<text>` to the clipboard (selection `c`) and
        // reports `wrote <text>`; `quit` ends.
        Some("clipboard") => {
            std::thread::spawn(|| {
                std::thread::sleep(KERNEL_LIFETIME);
                std::process::exit(0);
            });
            if writeln!(out, "ready").and_then(|()| out.flush()).is_err() {
                return 1;
            }
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { return 1 };
                let Some(text) = line.trim().strip_prefix("w ") else { return 0 };
                let osc = format!("\x1b]52;c;{}\x07", base64(text.as_bytes()));
                if writeln!(out, "{osc}wrote {text}").and_then(|()| out.flush()).is_err() {
                    return 1;
                }
            }
            0
        }
        Some("print") => {
            let count: u64 = args.get(1).and_then(|n| n.parse().ok()).unwrap_or(10);
            let code: i32 = args.get(2).and_then(|n| n.parse().ok()).unwrap_or(0);
            for n in 0..count {
                if writeln!(out, "line {n}").is_err() {
                    return 1;
                }
            }
            let _ = out.flush();
            code
        }
        Some("wait") => {
            if writeln!(out, "ready").and_then(|()| out.flush()).is_err() {
                return 1;
            }
            drop(out);
            std::thread::sleep(KERNEL_LIFETIME);
            0
        }
        Some("print-gated") => {
            let count: u64 = args.get(1).and_then(|n| n.parse().ok()).unwrap_or(10);
            let Some(gate) = args.get(2).map(std::path::PathBuf::from) else { return EXIT_USAGE };
            let code: i32 = args.get(3).and_then(|n| n.parse().ok()).unwrap_or(0);
            let before: u64 = args.get(4).and_then(|n| n.parse().ok()).unwrap_or(count / 2);
            let print = |out: &mut std::io::StdoutLock<'_>, lines: std::ops::Range<u64>| {
                lines.into_iter().all(|n| writeln!(out, "line {n}").is_ok()) && out.flush().is_ok()
            };
            if !print(&mut out, 0..before.min(count)) {
                return 1;
            }
            let deadline = std::time::Instant::now() + KERNEL_LIFETIME;
            while !gate.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            if !print(&mut out, before.min(count)..count) {
                return 1;
            }
            code
        }
        _ => EXIT_USAGE,
    }
}

/// Standard base64 (RFC 4648 §4) of `bytes`, padded: the data of an OSC 52 write.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let byte = |at: usize| u32::from(chunk.get(at).copied().unwrap_or(0));
        let word = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        for at in 0..4 {
            if at <= chunk.len() {
                out.push(char::from(ALPHABET[(word >> (18 - 6 * at) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The whole of `main` of the helper client executable. Returns the process exit code.
#[must_use]
pub fn helper_main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("kernel") {
        return kernel(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("sweep") {
        let sweep = sweep_leftovers();
        println!(
            "sweep: {} stale marker(s), {} daemon(s) stopped, {} still running, {} file(s) \
             refused",
            sweep.stale, sweep.stopped, sweep.still_running, sweep.refused
        );
        return i32::from(sweep.still_running != 0 || sweep.refused != 0);
    }
    if args.first().map(String::as_str) == Some("leak") {
        return leak(args.get(1));
    }
    let invocation = match Invocation::parse(&args) {
        Ok(invocation) => invocation,
        Err(error) => {
            eprintln!("it-client: {error:#}");
            return EXIT_USAGE;
        }
    };

    // The hard bound on this process's life (COMMON.md: a helper must not outlive a test
    // that crashed).
    let lifetime = invocation.lifetime;
    std::thread::spawn(move || {
        std::thread::sleep(lifetime);
        say("expired", &format!("after={}s", lifetime.as_secs()));
        std::process::exit(EXIT_EXPIRED);
    });

    let mut state = State { options: invocation.options, client: None };
    for step in invocation.steps {
        if let Err(error) = state.run(step) {
            let text = format!("{error:#}").replace(['\r', '\n'], " ");
            eprintln!("it-client: step {} failed: {error:#}", step.to_arg());
            say("violation", &format!("step={} {text}", step.to_arg()));
            return EXIT_VIOLATION;
        }
    }
    // Disconnect in good order before reporting the end.
    drop(state);
    say("bye", "");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_step_survives_the_command_line() {
        let steps = [
            Step::Gate,
            Step::Connect,
            Step::Status { count: 7 },
            Step::Watch,
            Step::Flood,
            Step::Cycle { count: 500 },
            Step::RawPipeline { count: 300 },
            Step::RawUnread,
            Step::Garbage { rounds: 200 },
        ];
        for step in steps {
            assert_eq!(Step::from_arg(&step.to_arg()).unwrap(), step, "{}", step.to_arg());
        }
    }

    #[test]
    fn malformed_steps_are_refused() {
        for arg in ["", "dance", "status", "status:x", "cycle:1:2", "gate:1", "watch:1"] {
            assert!(Step::from_arg(arg).is_err(), "{arg:?}");
        }
    }

    #[test]
    fn report_lines_are_parsed() {
        let line =
            Line::parse("@@ connected instance=0a1b spawned=none method=breakaway ms=3").unwrap();
        assert_eq!(line.kind, "connected");
        assert_eq!(line.field("instance"), Some("0a1b"));
        assert_eq!(line.num("ms").unwrap(), 3);
        assert_eq!(line.field("method"), Some("breakaway"));
        assert_eq!(line.field("spawned"), Some("none"));
        assert!(line.num("spawned").is_err());
        assert_eq!(
            Line::parse("@@ bye ").unwrap(),
            Line { kind: "bye".into(), text: String::new() }
        );
        assert_eq!(Line::parse("chatter"), None);
    }

    #[test]
    fn the_helper_command_line_is_parsed() {
        let args: Vec<String> =
            ["--channel", "t-x-1-1", "--lifetime-secs", "7", "--", "connect", "status:3"]
                .iter()
                .map(ToString::to_string)
                .collect();
        let invocation = Invocation::parse(&args).unwrap();
        assert_eq!(invocation.options.channel.as_str(), "t-x-1-1");
        assert_eq!(invocation.options.autostart, Autostart::Never);
        assert_eq!(invocation.lifetime, Duration::from_secs(7));
        assert_eq!(invocation.steps, [Step::Connect, Step::Status { count: 3 }]);

        // Autostart needs the daemon binary and the data directory.
        let args: Vec<String> =
            ["--channel", "t-x-1-1", "--autostart"].iter().map(ToString::to_string).collect();
        assert!(Invocation::parse(&args).is_err());
        assert!(Invocation::parse(&["--bogus".to_owned()]).is_err());
    }
}
