//! The agent's work (see the crate documentation): A-1 on the standard streams.
//!
//! Threads, none of which polls:
//!
//! * the **main** thread reads the host's frames from standard input and dispatches them;
//! * per stream towards the host, a **source** thread reads (the terminal, the kernel channel,
//!   each producer connection) only while that stream has credit ([`relay_out`]), so a flood in
//!   the distribution blocks in the operating system once the window is used up;
//! * per stream from the host, a **sink** thread writes what the main thread queued (at most
//!   the window, A-1 refuses more) and returns credit once written ([`Sink`]);
//! * the **waiter** reports the kernel's exit status; the **interrupter** writes Ctrl-C;
//! * a thread per path translation, at most [`MAX_TRANSLATIONS`] at a time.
//!
//! Frames to the host are written whole under one lock ([`Shared::send`]).

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufWriter, PipeReader, PipeWriter, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use console_domain::ExitStatus;
use console_pty::{InheritedPipe, Pty, PtyBackend, PtyError, PtySize, SpawnSpec};
use console_wsl::protocol::{
    A1Error, AGENT_PREAMBLE, ChannelFds, CreditWindow, HOST_PREAMBLE, Hello, Inflow, MAX_DATA,
    MAX_TRANSLATIONS, Refusal, Signal, Spawn, SpawnFailure, Stream, ToAgent, ToHost, Translation,
    VERSION, build_id, read_preamble,
};

use crate::crop::Crop;
use crate::passwd;
use crate::runtime::{self, SessionDir};
use crate::translate;

/// Writes one diagnostic line to standard error, which the session host keeps for its log. A
/// standard error that is gone or full is ignored: the agent never fails because of it.
pub fn log(message: &str) {
    let _ = writeln!(io::stderr(), "console-wsl-agent: {message}");
}

/// Exit status when the agent refuses to serve (root, no user).
const EXIT_REFUSED: i32 = 3;

/// Exit status after a protocol error or a failed start.
const EXIT_FAILED: i32 = 1;

/// What the agent's threads share.
pub struct Shared {
    out: Mutex<Option<BufWriter<io::Stdout>>>,
    credits: Mutex<Credits>,
    credit_changed: Condvar,
}

/// The credit of every stream towards the host.
#[derive(Default)]
struct Credits {
    windows: HashMap<Stream, CreditWindow>,
    closed: bool,
}

impl Shared {
    fn new() -> Shared {
        Shared {
            out: Mutex::new(Some(BufWriter::with_capacity(MAX_DATA + 64, io::stdout()))),
            credits: Mutex::new(Credits::default()),
            credit_changed: Condvar::new(),
        }
    }

    /// Writes one frame, whole. `false` once standard output is gone (the host is gone; the
    /// main thread sees the end of its input next).
    pub fn send(&self, message: &ToHost) -> bool {
        let frame = match message.encode() {
            Ok(frame) => frame,
            Err(error) => {
                log(&format!("a message could not be encoded: {error}"));
                return false;
            }
        };
        let mut out = self.out.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(writer) = out.as_mut() else { return false };
        if writer.write_all(&frame).and_then(|()| writer.flush()).is_err() {
            *out = None;
            return false;
        }
        true
    }

    /// Opens `stream` towards the host with a full window.
    pub fn open(&self, stream: Stream) {
        let mut credits = self.lock_credits();
        credits.windows.insert(stream, CreditWindow::new(stream.window(true)));
    }

    /// Forgets `stream`: its source stops waiting.
    pub fn forget(&self, stream: Stream) {
        self.lock_credits().windows.remove(&stream);
        self.credit_changed.notify_all();
    }

    /// Waits until `stream` has credit and takes up to `wanted` bytes of it. `None` when the
    /// stream was forgotten or the agent ends.
    pub fn take(&self, stream: Stream, wanted: usize) -> Option<usize> {
        let mut credits = self.lock_credits();
        loop {
            if credits.closed {
                return None;
            }
            let window = credits.windows.get_mut(&stream)?;
            let taken = window.take(wanted);
            if taken > 0 {
                return Some(taken);
            }
            credits = self
                .credit_changed
                .wait(credits)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// The host returned `bytes` of `stream`. Credit for a producer connection that is gone is
    /// ignored (it crossed the close); more than was sent is a protocol violation.
    fn grant(&self, stream: Stream, bytes: u32) -> Result<(), A1Error> {
        let mut credits = self.lock_credits();
        match credits.windows.get_mut(&stream) {
            Some(window) => window.grant(bytes)?,
            None if matches!(stream, Stream::Crop(_)) => {}
            None => return Err(A1Error::Violation("credit for a stream that is not open")),
        }
        drop(credits);
        self.credit_changed.notify_all();
        Ok(())
    }

    /// Wakes every source for good.
    fn close(&self) {
        self.lock_credits().closed = true;
        self.credit_changed.notify_all();
    }

    fn lock_credits(&self) -> std::sync::MutexGuard<'_, Credits> {
        self.credits.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A frame of at least this many bytes is output of a flood: a pseudoterminal gives a few KiB
/// per read then, and an interactive echo or prompt far less *(tunable)*.
const FLOOD_READ: usize = 2048;

/// How long a frame of a flood waits for the reads behind it before it goes out *(tunable)*.
/// Every frame is a write through `wsl.exe`'s relay out of the VM, which costs far more than
/// a read of the pseudoterminal (under nested virtualization, tens of microseconds and up), so
/// fewer, larger frames carry a flood faster (spec §1.5 M-08). Only a flood waits: a frame
/// waits when it and the frame before it are each at least [`FLOOD_READ`] (a sustained burst);
/// an echo, a prompt, or the first frame of a burst goes out as soon as the reads already
/// waiting are joined. The wait is at most this long per frame, so a flood's last frame is
/// late by at most this much.
const FLOOD_JOIN: Duration = Duration::from_millis(2);

/// Reads `source` into frames for `stream`, as credit allows, starting with `first`; at the
/// end of `source` sends `end`.
pub fn relay_out(
    shared: &Shared,
    stream: Stream,
    mut source: impl Read + Send + 'static,
    first: Vec<u8>,
    data: impl Fn(Vec<u8>) -> ToHost,
    end: ToHost,
) {
    let mut first = first;
    while !first.is_empty() {
        let Some(taken) = shared.take(stream, first.len()) else { return };
        let rest = first.split_off(taken);
        if !shared.send(&data(std::mem::replace(&mut first, rest))) {
            return;
        }
    }
    // A reader thread reads chunks of `CHUNK` bytes into a queue of `READ_AHEAD`; this thread
    // sends them as credit allows, joining the chunks already waiting into one frame. So a
    // flood goes out in frames of up to `MAX_DATA` bytes (a pseudoterminal gives a few KiB per
    // read), and a lone chunk goes out at once. Read but not yet sent are at most 224 KiB: the
    // queue (128 KiB), the chunk the reader hands over (16 KiB), the frame waiting for credit
    // (64 KiB), and the chunk carried to the next frame (16 KiB). A program that floods while
    // the host takes nothing blocks once the credit and these are used up.
    const CHUNK: usize = 16 * 1024;
    const READ_AHEAD: usize = 8;
    let (chunks_tx, chunks) = std::sync::mpsc::sync_channel::<Vec<u8>>(READ_AHEAD);
    let read_ahead = std::thread::Builder::new().name("relay-read".into()).spawn(move || {
        let mut buffer = vec![0u8; CHUNK];
        loop {
            match source.read(&mut buffer) {
                Ok(0) => return,
                Ok(read) => {
                    if chunks_tx.send(buffer[..read].to_vec()).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    });
    if read_ahead.is_err() {
        log("no thread to read a stream ahead; it ends");
        shared.send(&end);
        return;
    }
    let mut carried: Option<Vec<u8>> = None;
    // The frame before was a flood's (`FLOOD_JOIN`).
    let mut flooding = false;
    loop {
        let mut frame = match carried.take() {
            Some(chunk) => chunk,
            None => match chunks.recv() {
                Ok(chunk) => chunk,
                Err(_) => break,
            },
        };
        // In a flood a frame waits up to `FLOOD_JOIN` for the reads behind it (see
        // `FLOOD_JOIN`); anything else goes out at once.
        let deadline = std::time::Instant::now() + FLOOD_JOIN;
        while frame.len() < MAX_DATA {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let next = if flooding && frame.len() >= FLOOD_READ && !left.is_zero() {
                chunks.recv_timeout(left).map_err(|_| ())
            } else {
                chunks.try_recv().map_err(|_| ())
            };
            match next {
                Ok(chunk) if frame.len() + chunk.len() <= MAX_DATA => {
                    frame.extend_from_slice(&chunk)
                }
                Ok(chunk) => {
                    carried = Some(chunk);
                    break;
                }
                Err(()) => break,
            }
        }
        flooding = frame.len() >= FLOOD_READ;
        let mut rest = frame.as_slice();
        while !rest.is_empty() {
            let Some(taken) = shared.take(stream, rest.len()) else { return };
            if !shared.send(&data(rest[..taken].to_vec())) {
                return;
            }
            rest = &rest[taken..];
        }
    }
    shared.send(&end);
}

/// What a sink thread does next.
enum SinkJob {
    Data(Vec<u8>),
    Close,
}

/// A stream from the host: the main thread queues, a thread writes and returns credit.
pub struct Sink {
    jobs: mpsc::Sender<SinkJob>,
    inflow: Arc<Mutex<Inflow>>,
}

impl Sink {
    /// Starts the thread that writes `stream` into `target`.
    pub fn start(
        shared: Arc<Shared>,
        stream: Stream,
        target: impl Write + Send + 'static,
        name: &str,
    ) -> io::Result<Sink> {
        let (jobs, inbox) = mpsc::channel::<SinkJob>();
        let inflow = Arc::new(Mutex::new(Inflow::new(stream.window(false))));
        let credited = Arc::clone(&inflow);
        std::thread::Builder::new().name(name.into()).spawn(move || {
            let mut target = Some(target);
            while let Ok(SinkJob::Data(bytes)) = inbox.recv() {
                if let Some(writer) = target.as_mut()
                    && writer.write_all(&bytes).and_then(|()| writer.flush()).is_err()
                {
                    // The target is gone; what follows is dropped, and still credited, so
                    // that the host never waits for it.
                    target = None;
                }
                let credit = credited
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .consumed(bytes.len());
                if let Some(bytes) = credit
                    && !shared.send(&ToHost::Credit { stream, bytes })
                {
                    return;
                }
            }
        })?;
        Ok(Sink { jobs, inflow })
    }

    /// Queues `bytes`; more than the window in flight is a protocol violation.
    pub fn push(&self, bytes: Vec<u8>) -> Result<(), A1Error> {
        self.inflow
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .received(bytes.len())?;
        // The thread lives until `close`; if it ended, the target is gone anyway.
        let _ = self.jobs.send(SinkJob::Data(bytes));
        Ok(())
    }

    /// Ends the thread after what is queued; the target is closed.
    pub fn close(&self) {
        let _ = self.jobs.send(SinkJob::Close);
    }
}

/// The running kernel.
struct Kernel {
    pty: Arc<Pty>,
    input: Sink,
    channel: Option<Sink>,
    interrupts: mpsc::SyncSender<()>,
}

/// The kernel channel's pipes, made before the hello (A-1 `Hello.channel`).
struct ChannelPipes {
    inherited: Vec<InheritedPipe>,
    to_shell: PipeWriter,
    from_shell: PipeReader,
    fds: ChannelFds,
}

fn channel_pipes() -> Option<ChannelPipes> {
    let (from_host_read, to_shell) = console_pty::anonymous_pipe().ok()?;
    let (from_shell, to_host_write) = console_pty::anonymous_pipe().ok()?;
    let inherited = vec![
        InheritedPipe::reader(from_host_read).ok()?,
        InheritedPipe::writer(to_host_write).ok()?,
    ];
    let fds = ChannelFds {
        from_host: inherited[0].child_name().parse().ok()?,
        to_host: inherited[1].child_name().parse().ok()?,
    };
    Some(ChannelPipes { inherited, to_shell, from_shell, fds })
}

/// The agent's environment, as A-1 carries it.
fn own_environment() -> Vec<(Vec<u8>, Vec<u8>)> {
    std::env::vars_os()
        .map(|(name, value)| (name.into_vec(), value.into_vec()))
        .filter(|(name, value)| {
            !name.is_empty() && !name.contains(&b'=') && !name.contains(&0) && !value.contains(&0)
        })
        .collect()
}

/// The program of a `Spawn`: a path with `/` as it is; a bare name looked up on the `PATH`
/// of the kernel's environment.
fn resolve(program: &[u8], env: &[(Vec<u8>, Vec<u8>)]) -> PathBuf {
    let path = PathBuf::from(OsStr::from_bytes(program));
    if program.contains(&b'/') {
        return path;
    }
    let search = env.iter().find(|(name, _)| name == b"PATH").map(|(_, value)| value.as_slice());
    let found = search.and_then(|search| {
        std::env::split_paths(OsStr::from_bytes(search))
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(&path))
            .find(|candidate| candidate.is_file())
    });
    found.unwrap_or(path)
}

fn spawn_failure(error: &PtyError) -> SpawnFailure {
    match error {
        PtyError::ProgramNotAbsolute(_) | PtyError::ProgramNotFound(_) => {
            SpawnFailure::ProgramNotFound
        }
        PtyError::CwdNotFound(_) => SpawnFailure::CwdNotFound,
        PtyError::AccessDenied(_) => SpawnFailure::AccessDenied,
        PtyError::InvalidSize { .. } | PtyError::InvalidArgument(_) => SpawnFailure::BadRequest,
        _ => SpawnFailure::Other,
    }
}

/// Everything the agent set up before its hello.
struct Prepared {
    shared: Arc<Shared>,
    entry: passwd::Entry,
    session: Option<SessionDir>,
    listener: Option<std::os::unix::net::UnixListener>,
    channel: Option<ChannelPipes>,
    uid: u32,
}

/// Starts the kernel of `spawn`, and the threads that serve it.
fn start_kernel(
    prepared: &mut Prepared,
    spawn: Spawn,
) -> Result<(Kernel, Option<Arc<Crop>>), SpawnFailure> {
    if let Some(user) = &spawn.user
        && *user != prepared.entry.name
    {
        return Err(SpawnFailure::WrongUser);
    }
    if !spawn.files.is_empty() {
        let session = prepared.session.as_ref().ok_or(SpawnFailure::BadRequest)?;
        session.write_files(&spawn.files).map_err(|_| SpawnFailure::Other)?;
    }
    // The `console` command line next to the agent, copied into the session once checked and
    // on the kernel's `PATH` (spec §9.2). The kernel starts without it when it is missing or
    // fails the checks. It was installed below `$HOME`, as the agent was (the install's
    // `$HOME`, the user's passwd home when that is not absolute).
    if let (Some(cli), Some(session)) = (&spawn.cli, prepared.session.as_ref()) {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .unwrap_or_else(|| PathBuf::from(OsString::from_vec(prepared.entry.home.clone())));
        let install_dir = home.join(console_wsl::install::INSTALL_DIR);
        if let Err(error) = session.copy_cli(&install_dir, cli, prepared.uid) {
            eprintln!("console-wsl-agent: no console command line for the kernel: {error}");
        }
    }
    let pipes = if spawn.channel {
        Some(prepared.channel.take().ok_or(SpawnFailure::BadRequest)?)
    } else {
        prepared.channel = None;
        None
    };
    let cwd = spawn.cwd.clone().unwrap_or_else(|| prepared.entry.home.clone());
    let spec = SpawnSpec {
        program: resolve(&spawn.program, &spawn.env).into_os_string(),
        args: spawn.args.iter().map(|arg| OsString::from_vec(arg.clone())).collect(),
        cwd: Some(PathBuf::from(OsString::from_vec(cwd))),
        env: spawn
            .env
            .iter()
            .map(|(name, value)| {
                (OsString::from_vec(name.clone()), OsString::from_vec(value.clone()))
            })
            .collect(),
        size: PtySize::new(spawn.cols, spawn.rows),
    };
    let backend = PtyBackend::native_default().map_err(|_| SpawnFailure::Other)?;
    let (inherited, ends) = match pipes {
        Some(ChannelPipes { inherited, to_shell, from_shell, .. }) => {
            (inherited, Some((to_shell, from_shell)))
        }
        None => (Vec::new(), None),
    };
    let (pty, reader, writer) =
        Pty::spawn_inheriting(&backend, &spec, inherited).map_err(|error| spawn_failure(&error))?;
    let pty = Arc::new(pty);
    let shared = &prepared.shared;
    let failed = |_: io::Error| {
        let _ = pty.kill();
        SpawnFailure::Other
    };

    shared.open(Stream::Pty);
    let source = Arc::clone(shared);
    std::thread::Builder::new()
        .name("pty-read".into())
        .spawn(move || {
            relay_out(&source, Stream::Pty, reader, Vec::new(), ToHost::PtyOutput, ToHost::PtyEnd);
        })
        .map_err(failed)?;
    let input =
        Sink::start(Arc::clone(shared), Stream::Pty, writer, "pty-write").map_err(failed)?;
    let channel = match ends {
        Some((to_shell, from_shell)) => {
            shared.open(Stream::Channel);
            let source = Arc::clone(shared);
            std::thread::Builder::new()
                .name("channel-read".into())
                .spawn(move || {
                    relay_out(
                        &source,
                        Stream::Channel,
                        from_shell,
                        Vec::new(),
                        ToHost::ChannelOutput,
                        ToHost::ChannelEnd,
                    );
                })
                .map_err(failed)?;
            Some(
                Sink::start(Arc::clone(shared), Stream::Channel, to_shell, "channel-write")
                    .map_err(failed)?,
            )
        }
        None => None,
    };
    let waited = Arc::clone(&pty);
    let reporter = Arc::clone(shared);
    std::thread::Builder::new()
        .name("pty-wait".into())
        .spawn(move || {
            loop {
                match waited.wait(Duration::from_secs(3600)) {
                    Ok(Some(status)) => {
                        reporter.send(&ToHost::Exited(status));
                        return;
                    }
                    Ok(None) => {}
                    Err(_) => {
                        reporter.send(&ToHost::Exited(ExitStatus::Unknown));
                        return;
                    }
                }
            }
        })
        .map_err(failed)?;
    // One Ctrl-C may wait while one is written; more are merged into it.
    let (interrupts, requests) = mpsc::sync_channel::<()>(1);
    let interrupted = Arc::clone(&pty);
    std::thread::Builder::new()
        .name("pty-interrupt".into())
        .spawn(move || {
            while requests.recv().is_ok() {
                let _ = interrupted.interrupt();
            }
        })
        .map_err(failed)?;
    let crop = match (spawn.crop_token, prepared.listener.take()) {
        (Some(token), Some(listener)) => {
            Some(Crop::start(listener, token, prepared.uid, Arc::clone(shared)).map_err(failed)?)
        }
        _ => {
            if let Some(path) = prepared.session.as_ref().and_then(SessionDir::socket_path) {
                let _ = std::fs::remove_file(path);
            }
            None
        }
    };
    Ok((Kernel { pty, input, channel, interrupts }, crop))
}

/// Path translations in flight.
static TRANSLATING: AtomicUsize = AtomicUsize::new(0);

fn translate_request(
    shared: &Arc<Shared>,
    req: u32,
    to: console_wsl::protocol::Direction,
    path: Vec<u8>,
) {
    if TRANSLATING.fetch_add(1, Ordering::SeqCst) >= MAX_TRANSLATIONS {
        TRANSLATING.fetch_sub(1, Ordering::SeqCst);
        shared.send(&ToHost::Translated { req, result: Translation::Failed });
        return;
    }
    let worker = Arc::clone(shared);
    let started = std::thread::Builder::new().name("translate".into()).spawn(move || {
        let result = translate::translate(to, &path);
        TRANSLATING.fetch_sub(1, Ordering::SeqCst);
        worker.send(&ToHost::Translated { req, result });
    });
    if started.is_err() {
        TRANSLATING.fetch_sub(1, Ordering::SeqCst);
        shared.send(&ToHost::Translated { req, result: Translation::Failed });
    }
}

/// The agent's main function; returns its exit status.
pub fn run() -> i32 {
    let shared = Arc::new(Shared::new());
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 {
        // Spec §6.10: never as root.
        write_preamble();
        shared.send(&ToHost::Refused(Refusal::Root));
        return EXIT_REFUSED;
    }
    let Some(entry) = passwd::lookup(uid) else {
        write_preamble();
        shared.send(&ToHost::Refused(Refusal::NoUser));
        return EXIT_REFUSED;
    };
    let (session, directory_note) = SessionDir::create(uid);
    let listener = session
        .as_ref()
        .and_then(SessionDir::socket_path)
        .and_then(|path| std::os::unix::net::UnixListener::bind(path).ok());
    let crop_endpoint = listener
        .as_ref()
        .and(session.as_ref().and_then(SessionDir::socket_path))
        .map(|path| runtime::bytes(&path));
    let channel = channel_pipes();
    let hello = Hello {
        version: VERSION,
        build: build_id(),
        uid,
        user: entry.name.clone(),
        home: entry.home.clone(),
        shell: entry.shell.clone(),
        env: own_environment(),
        channel: channel.as_ref().map(|pipes| pipes.fds),
        files_dir: session.as_ref().map(SessionDir::files_dir_bytes),
        crop_endpoint,
        directory_note,
    };
    write_preamble();
    if !shared.send(&ToHost::Hello(hello)) {
        return EXIT_FAILED;
    }
    let mut prepared = Prepared { shared, entry, session, listener, channel, uid };
    let code = serve(&mut prepared);
    prepared.shared.close();
    code
}

fn write_preamble() {
    let mut stdout = io::stdout();
    let _ = stdout.write_all(&AGENT_PREAMBLE).and_then(|()| stdout.flush());
}

/// Reads and carries out the host's frames until its stream ends.
fn serve(prepared: &mut Prepared) -> i32 {
    let mut input = io::stdin().lock();
    if read_preamble(&mut input, &HOST_PREAMBLE).is_err() {
        return EXIT_FAILED;
    }
    let mut kernel: Option<Kernel> = None;
    let mut crop: Option<Arc<Crop>> = None;
    let shared = Arc::clone(&prepared.shared);
    let ended = |kernel: &Option<Kernel>, code: i32| {
        if let Some(kernel) = kernel {
            let _ = kernel.pty.kill();
        }
        code
    };
    loop {
        let message = match ToAgent::read_from(&mut input) {
            Ok(Some(message)) => message,
            // The host closed the stream, or is gone.
            Ok(None) => return ended(&kernel, 0),
            Err(error) => {
                log(&error.to_string());
                return ended(&kernel, EXIT_FAILED);
            }
        };
        let message = match message {
            ToAgent::Spawn(_) if kernel.is_some() => {
                log("a second spawn");
                return ended(&kernel, EXIT_FAILED);
            }
            ToAgent::Spawn(spawn) => match start_kernel(prepared, spawn) {
                Ok((started, relay)) => {
                    shared.send(&ToHost::Spawned { pid: started.pty.pid() });
                    kernel = Some(started);
                    crop = relay;
                    continue;
                }
                Err(failure) => {
                    shared.send(&ToHost::SpawnFailed(failure));
                    return EXIT_FAILED;
                }
            },
            ToAgent::Translate { req, to, path } => {
                translate_request(&shared, req, to, path);
                continue;
            }
            other => other,
        };
        let Some(running) = kernel.as_ref() else {
            log("a message before the spawn");
            return EXIT_FAILED;
        };
        let handled = match message {
            ToAgent::Spawn(_) | ToAgent::Translate { .. } => Ok(()),
            ToAgent::PtyInput(bytes) => running.input.push(bytes),
            ToAgent::ChannelInput(bytes) => match &running.channel {
                Some(channel) => channel.push(bytes),
                None => Err(A1Error::Violation("channel input without a channel")),
            },
            ToAgent::CloseChannel => {
                if let Some(channel) = &running.channel {
                    channel.close();
                }
                Ok(())
            }
            ToAgent::Resize { cols, rows } => {
                let _ = running.pty.resize(PtySize::new(cols, rows));
                Ok(())
            }
            ToAgent::Signal(signal) => {
                match signal {
                    Signal::Interrupt => {
                        let _ = running.interrupts.try_send(());
                    }
                    Signal::Terminate => {
                        let _ = running.pty.terminate();
                    }
                    Signal::Kill => {
                        let _ = running.pty.kill();
                    }
                }
                Ok(())
            }
            ToAgent::Credit { stream, bytes } => shared.grant(stream, bytes),
            ToAgent::CropData { conn, data } => match &crop {
                Some(crop) => crop.data(conn, data),
                None => Err(A1Error::Violation("CROP data without CROP")),
            },
            ToAgent::CropClose { conn } => {
                if let Some(crop) = &crop {
                    crop.close(conn);
                }
                Ok(())
            }
        };
        if let Err(error) = handled {
            log(&error.to_string());
            return ended(&kernel, EXIT_FAILED);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_names_are_looked_up_on_the_kernels_path() {
        let env = vec![(b"PATH".to_vec(), b"relative:/nonexistent:/bin:/usr/bin".to_vec())];
        let sh = resolve(b"sh", &env);
        assert!(sh.is_absolute() && sh.ends_with("sh"), "{sh:?}");
        assert_eq!(resolve(b"/opt/x/zsh", &env), PathBuf::from("/opt/x/zsh"));
        assert_eq!(resolve(b"no-such-program-here", &env), PathBuf::from("no-such-program-here"));
        assert_eq!(resolve(b"sh", &[]), PathBuf::from("sh"));
    }

    #[test]
    fn the_environment_carries_only_what_a1_can() {
        for (name, value) in own_environment() {
            assert!(!name.is_empty() && !name.contains(&b'=') && !value.contains(&0));
        }
    }
}
