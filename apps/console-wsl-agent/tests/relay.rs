//! The agent and the session host's WSL2 backend together, over pipes, on Linux (spec §6.10,
//! ADR-116): the real agent binary, started directly instead of through `wsl.exe`, driven by
//! `console_pty::wsl` exactly as the session host drives it.
//!
//! Every test skips with a visible reason on other platforms. Sessions are hermetic: `HOME`
//! points into a temporary directory.

use std::ffi::OsString;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use console_domain::ExitStatus;
use console_domain::env::ExecEnv;
use console_domain::ids::RunId;
use console_domain::kernel::{KernelLevel, LaunchSpec};
use console_kernel::{
    BootstrapRequest, ChannelNames, HostMessage, LineReader, ShellMessage, Token, plan,
};
use console_pty::wsl::protocol::{Hello, PTY_OUTPUT_WINDOW, Refusal, Spawn, SpawnFile};
use console_pty::wsl::{
    Agent, AgentCommand, AgentEnd, Cancel, WslError, WslPty, WslReader, WslSession, WslWriter,
};

const TIMEOUT: Duration = Duration::from_secs(30);

fn linux(test: &str) -> bool {
    let linux = std::env::consts::OS == "linux";
    if !linux {
        println!(
            "SKIP {test}: the agent runs inside a Linux distribution; this is {}",
            std::env::consts::OS
        );
    }
    linux
}

fn agent_program() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_console-wsl-agent"))
}

/// The agent's command, with a hermetic home and `PATH` (`path_first` before the system's).
fn command(home: &Path, path_first: Option<&Path>) -> AgentCommand {
    let mut path = path_first.map(|dir| format!("{}:", dir.display())).unwrap_or_default();
    path.push_str("/usr/local/bin:/usr/bin:/bin");
    AgentCommand {
        program: agent_program(),
        args: Vec::new(),
        env: vec![
            ("PATH".into(), path.into()),
            ("HOME".into(), home.as_os_str().to_owned()),
            ("LANG".into(), "C.UTF-8".into()),
        ],
    }
}

fn start(home: &Path) -> Result<Agent> {
    Agent::start(&command(home, None), TIMEOUT, &Cancel::new()).context("the agent did not start")
}

/// A plain `Spawn` of `program` with `args` and the agent's own environment.
fn plain(hello: &Hello, program: &str, args: &[&str]) -> Spawn {
    Spawn {
        program: program.as_bytes().to_vec(),
        args: args.iter().map(|arg| arg.as_bytes().to_vec()).collect(),
        env: hello.env.clone(),
        cwd: None,
        cols: 80,
        rows: 24,
        files: Vec::new(),
        channel: false,
        user: None,
        crop_token: None,
        cli: None,
    }
}

/// What the terminal wrote, and whether its output ended; shared with the collecting thread.
type Seen = Arc<(Mutex<(Vec<u8>, bool)>, Condvar)>;

/// Everything the terminal wrote, collected by a thread.
struct Screen {
    shared: Seen,
}

impl Screen {
    fn collect(mut reader: WslReader) -> Screen {
        let shared = Arc::new((Mutex::new((Vec::new(), false)), Condvar::new()));
        let writer = Arc::clone(&shared);
        std::thread::spawn(move || {
            let mut buffer = vec![0u8; 16 * 1024];
            loop {
                let read = reader.read(&mut buffer).unwrap_or(0);
                let (lock, changed) = &*writer;
                let mut screen = lock.lock().unwrap();
                if read == 0 {
                    screen.1 = true;
                    changed.notify_all();
                    return;
                }
                screen.0.extend_from_slice(&buffer[..read]);
                changed.notify_all();
            }
        });
        Screen { shared }
    }

    /// Waits until the output contains `text`.
    fn wait_for(&self, text: &str) -> Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        let (lock, changed) = &*self.shared;
        let mut screen = lock.lock().unwrap();
        loop {
            if screen.0.windows(text.len()).any(|window| window == text.as_bytes()) {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !screen.1 && !left.is_zero(),
                "no {text:?} in {:?}",
                String::from_utf8_lossy(&screen.0)
            );
            screen = changed.wait_timeout(screen, left).unwrap().0;
        }
    }

    /// Waits until the output has ended.
    fn wait_end(&self) -> Result<Vec<u8>> {
        let deadline = Instant::now() + TIMEOUT;
        let (lock, changed) = &*self.shared;
        let mut screen = lock.lock().unwrap();
        while !screen.1 {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "the output did not end");
            screen = changed.wait_timeout(screen, left).unwrap().0;
        }
        Ok(screen.0.clone())
    }
}

/// A started kernel: its operations, its input, and its collected output.
struct Running {
    pty: WslPty,
    writer: WslWriter,
    screen: Screen,
}

fn session(home: &Path, program: &str, args: &[&str]) -> Result<Running> {
    let agent = start(home)?;
    let spawn = plain(agent.hello(), program, args);
    let WslSession { pty, reader, writer, .. } = agent.spawn(spawn, TIMEOUT)?;
    Ok(Running { pty, writer, screen: Screen::collect(reader) })
}

#[cfg(unix)]
#[test]
fn the_hello_names_the_user_from_passwd_and_never_root() -> Result<()> {
    if !linux("the_hello_names_the_user_from_passwd_and_never_root") {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let agent = start(home.path())?;
    let hello = agent.hello();
    ensure!(hello.uid != 0, "the agent ran as root");
    ensure!(!hello.user.is_empty());
    ensure!(hello.shell.starts_with(b"/"), "{:?}", String::from_utf8_lossy(&hello.shell));
    ensure!(hello.channel.is_some(), "no channel");
    let files = hello.files_dir.as_ref().context("no files directory")?;
    ensure!(files.starts_with(b"/") && files.ends_with(b"/"));
    // The directory is private (ADR-115 item 5).
    let dir = Path::new(std::str::from_utf8(files)?);
    let parent = dir.parent().context("a session directory")?;
    use std::os::unix::fs::PermissionsExt;
    ensure!(std::fs::metadata(parent)?.permissions().mode() & 0o077 == 0);
    ensure!(hello.env.iter().any(
        |(name, value)| name == b"HOME" && value == home.path().as_os_str().as_encoded_bytes()
    ));
    // Without `XDG_RUNTIME_DIR`, a private `$HOME/.cache/console` is the first choice, and
    // nothing was passed over.
    ensure!(dir.starts_with(home.path().join(".cache").join("console")), "{dir:?}");
    ensure!(hello.directory_note.is_none(), "{:?}", hello.directory_note);
    drop(agent);
    Ok(())
}

/// Review F7: a `$HOME/.cache` that others can write is passed over, said in the hello, and the
/// agent still has a private directory (`/tmp/console-<uid>`).
#[cfg(unix)]
#[test]
fn a_cache_directory_that_is_not_private_is_passed_over_and_said() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if !linux("a_cache_directory_that_is_not_private_is_passed_over_and_said") {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let cache = home.path().join(".cache");
    std::fs::create_dir(&cache)?;
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o777))?;
    let agent = start(home.path())?;
    let hello = agent.hello();
    let note = String::from_utf8(hello.directory_note.clone().context("a note")?)?;
    ensure!(note.contains(".cache is not private"), "{note}");
    let files = String::from_utf8(hello.files_dir.clone().context("a files directory")?)?;
    ensure!(!files.starts_with(&cache.display().to_string()), "{files}");
    ensure!(std::fs::read_dir(&cache)?.next().is_none(), "nothing was made in it");
    Ok(())
}

#[test]
fn input_output_and_the_exit_status_travel_through_the_agent() -> Result<()> {
    if !linux("input_output_and_the_exit_status_travel_through_the_agent") {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let script = "echo ready; read line; echo \"got:$line\"; exit 7";
    let mut running = session(home.path(), "/bin/sh", &["-c", script])?;
    running.screen.wait_for("ready")?;
    running.writer.write_all(b"hello agent\n")?;
    running.screen.wait_for("got:hello agent")?;
    ensure!(running.pty.wait(TIMEOUT) == Some(AgentEnd::Exited(ExitStatus::Code(7))));
    running.screen.wait_end()?;
    Ok(())
}

#[test]
fn a_bare_program_name_is_found_on_the_path() -> Result<()> {
    if !linux("a_bare_program_name_is_found_on_the_path") {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let running = session(home.path(), "sh", &["-c", "exit 4"])?;
    ensure!(running.pty.wait(TIMEOUT) == Some(AgentEnd::Exited(ExitStatus::Code(4))));
    running.screen.wait_end()?;
    let agent = start(home.path())?;
    let missing = plain(agent.hello(), "/no/such/program", &[]);
    match agent.spawn(missing, TIMEOUT) {
        Err(WslError::SpawnFailed(failure)) => {
            ensure!(failure == console_pty::wsl::protocol::SpawnFailure::ProgramNotFound);
        }
        other => bail!("expected ProgramNotFound, got {:?}", other.map(|_| ())),
    }
    Ok(())
}

#[test]
fn a_resize_reaches_the_program() -> Result<()> {
    if !linux("a_resize_reaches_the_program") {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let mut running = session(home.path(), "/bin/sh", &["-c", "stty size; read _; stty size"])?;
    running.screen.wait_for("24 80")?;
    running.pty.resize(100, 40)?;
    // The resize frame goes before the input on the same stream.
    running.writer.write_all(b"\n")?;
    running.screen.wait_for("40 100")?;
    ensure!(running.pty.wait(TIMEOUT) == Some(AgentEnd::Exited(ExitStatus::Code(0))));
    Ok(())
}

#[test]
fn interrupt_terminate_and_kill_reach_the_process_group() -> Result<()> {
    if !linux("interrupt_terminate_and_kill_reach_the_process_group") {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    // Interrupt: Ctrl-C through the terminal, to the foreground process group.
    let script = "trap 'echo interrupted; exit 3' INT; echo ready; while :; do sleep 1; done";
    let running = session(home.path(), "/bin/sh", &["-c", script])?;
    running.screen.wait_for("ready")?;
    running.pty.interrupt()?;
    running.screen.wait_for("interrupted")?;
    ensure!(running.pty.wait(TIMEOUT) == Some(AgentEnd::Exited(ExitStatus::Code(3))));

    // Terminate: SIGHUP.
    let running = session(home.path(), "/bin/sh", &["-c", "echo ready; sleep 100"])?;
    running.screen.wait_for("ready")?;
    running.pty.terminate()?;
    ensure!(running.pty.wait(TIMEOUT) == Some(AgentEnd::Exited(ExitStatus::Signaled(1))));

    // Kill: SIGKILL, also for a program that ignores the hang-up.
    let script = "trap '' HUP; echo ready; sleep 100";
    let running = session(home.path(), "/bin/sh", &["-c", script])?;
    running.screen.wait_for("ready")?;
    running.pty.terminate()?;
    let ignored = running.pty.wait(Duration::from_millis(500));
    ensure!(ignored.is_none(), "the hang-up was ignored, yet: {ignored:?}");
    running.pty.kill()?;
    ensure!(running.pty.wait(TIMEOUT) == Some(AgentEnd::Exited(ExitStatus::Signaled(9))));
    Ok(())
}

/// Spec §6.5, §10.3: a program that floods its terminal while the host reads nothing never
/// grows the host's buffer beyond the A-1 window; every byte arrives, in order.
#[test]
fn a_flood_is_held_back_by_the_window_and_nothing_is_lost() -> Result<()> {
    if !linux("a_flood_is_held_back_by_the_window_and_nothing_is_lost") {
        return Ok(());
    }
    const FLOOD: usize = 16 * 1024 * 1024;
    let home = tempfile::tempdir()?;
    let agent = start(home.path())?;
    let script = format!("head -c {FLOOD} /dev/zero | tr '\\0' x; echo; echo flood-done");
    let spawn = plain(agent.hello(), "/bin/sh", &["-c", &script]);
    let mut session = agent.spawn(spawn, TIMEOUT)?;
    // Nobody reads for a while: the program must be held back.
    std::thread::sleep(Duration::from_secs(2));
    let held = session.pty.output_high_water();
    ensure!(held <= PTY_OUTPUT_WINDOW as usize, "{held} bytes held, window {PTY_OUTPUT_WINDOW}");
    ensure!(session.pty.try_wait().is_none(), "the program finished while nobody read");
    let started = Instant::now();
    let mut all = Vec::with_capacity(FLOOD + 64);
    session.reader.read_to_end(&mut all)?;
    let seconds = started.elapsed().as_secs_f64();
    let xs = all.iter().filter(|byte| **byte == b'x').count();
    ensure!(xs == FLOOD, "{xs} of {FLOOD} bytes arrived");
    ensure!(String::from_utf8_lossy(&all[all.len().saturating_sub(64)..]).contains("flood-done"));
    ensure!(session.pty.output_high_water() <= PTY_OUTPUT_WINDOW as usize);
    println!(
        "flood: {FLOOD} bytes through the agent in {seconds:.2} s ({:.1} MB/s, indicative)",
        FLOOD as f64 / seconds / 1e6
    );
    ensure!(session.pty.wait(TIMEOUT) == Some(AgentEnd::Exited(ExitStatus::Code(0))));
    Ok(())
}

/// The shell's path, if it is installed.
fn shell(name: &str) -> Option<String> {
    ["/usr/bin", "/bin", "/usr/local/bin"]
        .iter()
        .map(|dir| format!("{dir}/{name}"))
        .find(|path| Path::new(path).is_file())
}

/// A Full-level kernel of `program` through the agent: the plan the session host computes, the
/// files the agent writes, the channel the agent made.
fn full_spawn(hello: &Hello, program: &str, home: &Path) -> Result<Spawn> {
    let fds = hello.channel.context("no channel")?;
    let names =
        ChannelNames { from_host: fds.from_host.to_string(), to_host: fds.to_host.to_string() };
    let dir = String::from_utf8(hello.files_dir.clone().context("no files directory")?)?;
    let mut base: Vec<(String, String)> = hello
        .env
        .iter()
        .filter_map(|(name, value)| {
            Some((String::from_utf8(name.clone()).ok()?, String::from_utf8(value.clone()).ok()?))
        })
        .filter(|(name, _)| name != "HOME")
        .collect();
    base.push(("HOME".into(), home.display().to_string()));
    base.push(("TERM".into(), "xterm-256color".into()));
    let spec = LaunchSpec {
        env: ExecEnv::Host,
        program: program.to_owned(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    let request = BootstrapRequest {
        spec: &spec,
        base_env: &base,
        channel: Some(&names),
        integration_dir: Path::new(&dir),
        windows: false,
    };
    let plan = plan(&request)?;
    ensure!(plan.level == KernelLevel::Full);
    Ok(Spawn {
        program: plan.program.into_bytes(),
        args: plan.args.into_iter().map(String::into_bytes).collect(),
        env: plan.env.into_iter().map(|(n, v)| (n.into_bytes(), v.into_bytes())).collect(),
        cwd: Some(home.as_os_str().as_encoded_bytes().to_vec()),
        cols: 80,
        rows: 24,
        files: plan
            .files
            .into_iter()
            .map(|file| SpawnFile {
                path: file.relative_path.into_bytes(),
                contents: file.contents.into_bytes(),
            })
            .collect(),
        channel: true,
        user: None,
        crop_token: None,
        cli: None,
    })
}

/// Spec §4.4 through the agent: bash and zsh at Full level with the POSIX scripts.
#[test]
fn bash_and_zsh_run_at_full_level_through_the_posix_scripts() -> Result<()> {
    if !linux("bash_and_zsh_run_at_full_level_through_the_posix_scripts") {
        return Ok(());
    }
    let mut ran = 0;
    for name in ["bash", "zsh"] {
        let Some(program) = shell(name) else {
            println!("SKIP {name}: not installed on this machine");
            continue;
        };
        let home = tempfile::tempdir()?;
        let agent = start(home.path())?;
        let spawn = full_spawn(agent.hello(), &program, home.path())?;
        let session = agent.spawn(spawn, TIMEOUT)?;
        let WslSession { pty, reader, channel, .. } = session;
        let screen = Screen::collect(reader);
        let (mut to_shell, from_shell) = channel.context("the channel")?;
        let (lines_tx, lines) = std::sync::mpsc::channel::<ShellMessage>();
        std::thread::spawn(move || {
            let mut reader = LineReader::new(BufReader::new(from_shell));
            while let Ok(Some(Ok(line))) = reader.next_line() {
                if let Ok(message) = ShellMessage::decode_bytes(&line)
                    && lines_tx.send(message).is_err()
                {
                    return;
                }
            }
        });
        let send = |to_shell: &mut dyn Write, message: &HostMessage| -> Result<()> {
            to_shell.write_all(message.encode()?.as_bytes())?;
            Ok(())
        };
        send(&mut to_shell, &HostMessage::Init { token: Token::generate()? })?;
        let next = || lines.recv_timeout(Duration::from_secs(90)).context("no channel message");
        match next()? {
            ShellMessage::Hello { level, shell, .. } => {
                ensure!(level == KernelLevel::Full && shell == name, "{name}: {level:?} {shell}");
            }
            other => bail!("{name}: expected hello, got {other:?}"),
        }
        ensure!(matches!(next()?, ShellMessage::Ready { .. }), "{name}: no ready");
        let run_id = RunId::new();
        let text = "echo full-$((6*7)); false".to_owned();
        send(&mut to_shell, &HostMessage::Run { run_id, token: Token::generate()?, text })?;
        let exit = loop {
            match next()? {
                ShellMessage::Finished { run_id: id, exit, .. } if id == run_id => break exit,
                ShellMessage::Ready { .. } => {}
                other => bail!("{name}: expected finished, got {other:?}"),
            }
        };
        ensure!(exit == Some(1), "{name}: exit {exit:?}");
        screen.wait_for("full-42")?;
        // `exit` ends the kernel session normally (spec §4.4 item 6).
        let run_id = RunId::new();
        send(
            &mut to_shell,
            &HostMessage::Run { run_id, token: Token::generate()?, text: "exit 5".into() },
        )?;
        ensure!(pty.wait(TIMEOUT) == Some(AgentEnd::Exited(ExitStatus::Code(5))), "{name}: exit 5");
        println!("{name}: Full level through the agent");
        ran += 1;
    }
    if ran == 0 {
        println!("SKIP: neither bash nor zsh is installed");
    }
    Ok(())
}

/// Spec §9.1, ADR-115 item 5: a producer's connection is relayed only after the token.
#[cfg(unix)]
#[test]
fn crop_connections_are_relayed_after_the_session_token() -> Result<()> {
    use std::os::unix::net::UnixStream;

    use console_pty::wsl::CropEvent;
    if !linux("crop_connections_are_relayed_after_the_session_token") {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let agent = start(home.path())?;
    let endpoint = agent.hello().crop_endpoint.clone().context("no CROP socket")?;
    let endpoint = PathBuf::from(String::from_utf8(endpoint)?);
    let token = b"0123456789abcdef0123456789abcdef".to_vec();
    let spawn = Spawn {
        crop_token: Some(token.clone()),
        cli: None,
        ..plain(agent.hello(), "/bin/sh", &["-c", "sleep 30"])
    };
    let session = agent.spawn(spawn, TIMEOUT)?;
    let relay = session.crop.as_ref().context("a relay: the spawn gave a token")?;

    // A wrong token: closed, never relayed.
    let mut wrong = UnixStream::connect(&endpoint)?;
    wrong.write_all(b"ffffffffffffffffffffffffffffffff\nsecret payload")?;
    let mut rest = Vec::new();
    wrong.set_read_timeout(Some(TIMEOUT))?;
    let _ = wrong.read_to_end(&mut rest);
    ensure!(rest.is_empty());
    ensure!(
        relay.next_event(Duration::from_millis(500)).is_none(),
        "a refused connection was relayed"
    );

    // The right token: relayed both ways, and the close.
    let mut producer = UnixStream::connect(&endpoint)?;
    producer.write_all(&token)?;
    producer.write_all(b"\n{\"crop\":1}")?;
    let conn = match relay.next_event(TIMEOUT) {
        Some(CropEvent::Open { conn, pid }) => {
            ensure!(pid == Some(std::process::id()), "the producer's pid: {pid:?}");
            conn
        }
        other => bail!("expected an open connection, got {other:?}"),
    };
    let mut received = Vec::new();
    while received.len() < 10 {
        match relay.next_event(TIMEOUT) {
            Some(CropEvent::Data { conn: c, data }) if c == conn => received.extend(data),
            other => bail!("expected data, got {other:?}"),
        }
    }
    ensure!(received == b"{\"crop\":1}", "{:?}", String::from_utf8_lossy(&received));
    relay.send(conn, b"ok\n")?;
    let mut answer = [0u8; 3];
    producer.set_read_timeout(Some(TIMEOUT))?;
    producer.read_exact(&mut answer)?;
    ensure!(&answer == b"ok\n");
    drop(producer);
    ensure!(relay.next_event(TIMEOUT) == Some(CropEvent::Closed { conn }));
    relay.close(conn)?;
    session.pty.kill()?;
    Ok(())
}

/// Spec §13.4: paths are translated inside the distribution by `wslpath`, the path passed as
/// data after `--`. A stand-in `wslpath` on the agent's `PATH` checks the arguments.
#[cfg(unix)]
#[test]
fn paths_are_translated_with_wslpath() -> Result<()> {
    use console_pty::wsl::protocol::{Direction, Translation};

    if !linux("paths_are_translated_with_wslpath") {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let bin = tempfile::tempdir()?;
    let wslpath = bin.path().join("wslpath");
    std::fs::write(
        &wslpath,
        "#!/bin/sh\n[ \"$2\" = -- ] || exit 9\n[ \"$3\" = /none ] && exit 1\n\
         case $1 in -u) echo /mnt/c/x;; -w) printf '%s\\n' \"W:$3\";; *) exit 8;; esac\n",
    )?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wslpath, std::fs::Permissions::from_mode(0o755))?;
    let agent = Agent::start(&command(home.path(), Some(bin.path())), TIMEOUT, &Cancel::new())?;
    let to_linux = agent.translate(Direction::ToLinux, br"C:\x", TIMEOUT)?;
    ensure!(to_linux == Translation::Path(b"/mnt/c/x".to_vec()), "{to_linux:?}");
    let to_windows = agent.translate(Direction::ToWindows, b"/home/u/a b", TIMEOUT)?;
    ensure!(to_windows == Translation::Path(b"W:/home/u/a b".to_vec()), "{to_windows:?}");
    ensure!(agent.translate(Direction::ToWindows, b"/none", TIMEOUT)? == Translation::None);
    // The same after the kernel started.
    let hello = agent.hello().clone();
    let session = agent.spawn(plain(&hello, "/bin/sh", &["-c", "sleep 30"]), TIMEOUT)?;
    let again = session.pty.translate(Direction::ToLinux, br"C:\x", TIMEOUT)?;
    ensure!(again == Translation::Path(b"/mnt/c/x".to_vec()));
    session.pty.kill()?;
    Ok(())
}

/// Spec §6.10 "never as root": run as user 0 in a user namespace, the agent refuses. Skips with
/// a visible reason where unprivileged user namespaces are not available.
#[test]
fn the_agent_refuses_to_run_as_root() -> Result<()> {
    if !linux("the_agent_refuses_to_run_as_root") {
        return Ok(());
    }
    let unshare = ["/usr/bin/unshare", "/bin/unshare"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file());
    let Some(unshare) = unshare else {
        println!("SKIP the_agent_refuses_to_run_as_root: no unshare(1) on this machine");
        return Ok(());
    };
    let probe = std::process::Command::new(&unshare)
        .args(["--user", "--map-root-user", "id", "-u"])
        .output()?;
    if !probe.status.success() || probe.stdout.trim_ascii() != b"0" {
        println!(
            "SKIP the_agent_refuses_to_run_as_root: no unprivileged user namespace here ({})",
            String::from_utf8_lossy(&probe.stderr).trim()
        );
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let mut as_root = command(home.path(), None);
    as_root.args =
        vec!["--user".into(), "--map-root-user".into(), agent_program().into_os_string()];
    as_root.program = unshare;
    match Agent::start(&as_root, TIMEOUT, &Cancel::new()) {
        Err(WslError::Refused(Refusal::Root)) => Ok(()),
        other => bail!("expected a refusal, got {:?}", other.map(|_| ())),
    }
}

/// A malformed frame ends the agent with an error, never a panic, and its kernel with it.
#[test]
fn a_malformed_frame_ends_the_agent() -> Result<()> {
    if !linux("a_malformed_frame_ends_the_agent") {
        return Ok(());
    }
    use console_pty::wsl::protocol::{HOST_PREAMBLE, MAX_FRAME};
    let home = tempfile::tempdir()?;
    let mut child = command(home.path(), None).command().spawn()?;
    let mut stdin = child.stdin.take().context("stdin")?;
    stdin.write_all(&HOST_PREAMBLE)?;
    // A frame longer than allowed.
    stdin.write_all(&u32::try_from(MAX_FRAME + 1)?.to_le_bytes())?;
    stdin.write_all(&[0u8; 64])?;
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        ensure!(Instant::now() < deadline, "the agent did not end");
        std::thread::sleep(Duration::from_millis(20));
    };
    ensure!(status.code() == Some(1), "{status:?}");
    let mut stderr = String::new();
    child.stderr.take().context("stderr")?.read_to_string(&mut stderr)?;
    ensure!(!stderr.contains("panicked"), "{stderr}");
    Ok(())
}

/// Spec §6.8 "WSL VM shutdown": an agent that disappears without an exit report makes the
/// session lost; the kernel goes with it (its terminal hangs up).
#[test]
fn an_agent_that_disappears_is_lost() -> Result<()> {
    if !linux("an_agent_that_disappears_is_lost") {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    // `timeout` ends the agent with SIGTERM after two seconds: no exit report is sent.
    let mut dying = command(home.path(), None);
    dying.args = vec![OsString::from("2"), agent_program().into_os_string()];
    dying.program = PathBuf::from("/usr/bin/timeout");
    if !dying.program.is_file() {
        println!("SKIP an_agent_that_disappears_is_lost: no timeout(1) on this machine");
        return Ok(());
    }
    let agent = Agent::start(&dying, TIMEOUT, &Cancel::new())?;
    let hello = agent.hello().clone();
    let session = agent.spawn(plain(&hello, "/bin/sh", &["-c", "sleep 100"]), TIMEOUT)?;
    ensure!(session.pty.wait(TIMEOUT) == Some(AgentEnd::Lost));
    Ok(())
}
