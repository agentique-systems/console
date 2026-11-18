//! The kernel contract harness: a real shell in a real pseudoterminal (`console_pty`), with
//! its kernel channel, driven the way a session host drives it.
//!
//! * The shell is started from its bootstrap plan (`console_kernel::plan`) with the two pipe
//!   ends inherited, and `init` is written at once.
//! * A reader thread keeps everything the terminal writes and answers the console host's
//!   cursor-position requests (`CSI 6 n`), as the session host's emulator does (the pinned
//!   ConPTY waits for the answer, `docs/progress/archive-v1/spikes/M1-06-shells.md` §3.1).
//! * A second thread keeps every line the shell writes to the channel.
//! * Markers are found in the terminal stream by a scanner in this file (the production
//!   scanner belongs to `console-terminal`). A marker counts only with the token the harness
//!   issued for it.
//!
//! Sessions are hermetic by default: `HOME` (and on Windows `USERPROFILE`, `APPDATA`,
//! `LOCALAPPDATA`) point into a temporary directory, so profiles, rc files, and history files
//! are the test's own and no file of the machine's user is read or written. Every shell is
//! ended through its `Pty` (Job Object on Windows, process group elsewhere); `Drop` kills it.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use console_domain::env::ExecEnv;
use console_domain::ids::RunId;
use console_domain::kernel::{KernelLevel, LaunchSpec};
use console_kernel::marker::{INTRODUCER, Marker};
use console_kernel::{
    BootstrapPlan, BootstrapRequest, ChannelNames, HostMessage, LineReader, MessageError,
    ShellKind, ShellMessage, Token, plan,
};
use console_pty::{InheritedPipe, Pty, PtyBackend, PtyReader, PtySize, PtyWriter, SpawnSpec};

/// Bound for a shell to start and say hello (a cold PowerShell on a busy machine is slow).
pub const START_TIMEOUT: Duration = Duration::from_secs(90);
/// Bound for anything that should take milliseconds.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// Whether this process runs on Windows (a run-time check: this crate has no `cfg` of an OS).
pub fn windows() -> bool {
    std::env::consts::OS == "windows"
}

/// A shell under test, found on this machine.
#[derive(Debug, Clone)]
pub struct Shell {
    /// Which shell.
    pub kind: ShellKind,
    /// Absolute path of the program.
    pub program: PathBuf,
    /// Test only: a native relay (console-pty's `pty-fixture relay`) that carries the channel
    /// for a shell that cannot open inherited handles itself (Git Bash). Not a product path.
    pub relay: Option<PathBuf>,
    /// Variables this shell needs in its environment (a PowerShell the test installed).
    pub env: Vec<(String, String)>,
}

/// Reads the files of the PowerShell installation `kind` uses once per machine, before the
/// first test with that shell starts, so that start and first completion are not timed against
/// a disposable builder's disk.
///
/// A builder's volume is restored lazily from its image: the first read of each block is a
/// network fetch (measured 2026-11-18: 17 MiB of Windows PowerShell 5.1 in 12 s and 283 MiB of
/// PowerShell 7 in 55 s, then 0.7 s per start; `docs/progress/spikes/K.md`, "Cold start"). The
/// tests run as separate processes, so one reads at a time (a lock file in the temporary
/// directory) and the others wait for its marker, instead of fetching blocks side by side.
/// Only on a builder (every farm job sets `CONSOLE_DEV_CACHE`): a developer's machine has the
/// files local already and is spared the read. The files are only read; nothing about the shell
/// or the kernel changes. To be replaced by hydrating the volume at boot (STATUS follow-up).
fn warm_shell_files(kind: ShellKind) {
    fn read_tree(dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                read_tree(&path);
            } else {
                let _ = std::fs::read(&path);
            }
        }
    }
    let root =
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()));
    let (name, trees) = match kind {
        ShellKind::WindowsPowerShell => (
            "windows-powershell",
            vec![
                root.join("System32\\WindowsPowerShell"),
                root.join("Microsoft.NET\\assembly\\GAC_MSIL\\System.Management.Automation"),
                PathBuf::from("C:\\Program Files\\WindowsPowerShell"),
            ],
        ),
        ShellKind::Pwsh => ("pwsh", vec![PathBuf::from("C:\\Program Files\\PowerShell")]),
        _ => return,
    };
    let done = std::env::temp_dir().join(format!("console-kernel-tests-warm-{name}.done"));
    let lock = std::env::temp_dir().join("console-kernel-tests-warm.lock");
    // A reader that never finishes ends the wait.
    let until = Instant::now() + Duration::from_secs(240);
    while !done.exists() && Instant::now() < until {
        if std::fs::OpenOptions::new().write(true).create_new(true).open(&lock).is_ok() {
            for tree in &trees {
                read_tree(tree);
            }
            let _ = std::fs::write(&done, b"");
            let _ = std::fs::remove_file(&lock);
        } else {
            // A lock older than any reader needs belongs to a killed process (builders are
            // reused between runs).
            let stale = std::fs::metadata(&lock)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(150));
            if stale {
                let _ = std::fs::remove_file(&lock);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Shell {
    /// Finds `kind` with a Full-level kernel on this machine, or prints a visible skip reason
    /// and returns `None`.
    pub fn find(kind: ShellKind) -> Option<Shell> {
        let thread = std::thread::current();
        let test = thread.name().unwrap_or("?");
        if windows() && matches!(kind, ShellKind::Bash | ShellKind::Zsh | ShellKind::Fish) {
            // Git Bash (MSYS2) cannot use the channel's inherited handles: see
            // `msys::git_bash_and_inherited_handles` and K.md. It runs at Prompt level.
            eprintln!("SKIP {test}: {} on Windows (MSYS2) has no Full-level kernel", kind.name());
            return None;
        }
        let found = match kind {
            ShellKind::WindowsPowerShell if windows() => {
                let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
                let path =
                    Path::new(&root).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
                path.is_file().then_some(path)
            }
            ShellKind::WindowsPowerShell => None,
            // A disposable builder without PowerShell gets the pinned release (crate::tools).
            ShellKind::Pwsh if !windows() => {
                on_path("pwsh").or_else(|| crate::tools::builder().then(crate::tools::pwsh)?)
            }
            other => on_path(other.name()),
        };
        let mut env = Vec::new();
        if kind == ShellKind::Pwsh && !windows() && !crate::tools::has_icu() {
            // .NET needs ICU for culture data; without it PowerShell does not start.
            eprintln!(
                "note: no libicu on this machine; PowerShell runs with invariant globalization"
            );
            env.push(("DOTNET_SYSTEM_GLOBALIZATION_INVARIANT".into(), "1".into()));
        }
        match found {
            Some(program) => {
                if windows() && std::env::var_os("CONSOLE_DEV_CACHE").is_some() {
                    warm_shell_files(kind);
                }
                Some(Shell { kind, program, relay: None, env })
            }
            None => {
                eprintln!("SKIP {test}: {} is not installed on this machine", kind.name());
                None
            }
        }
    }

    /// Git Bash on Windows, if installed.
    pub fn git_bash() -> Option<Shell> {
        let program = PathBuf::from("C:\\Program Files\\Git\\bin\\bash.exe");
        if windows() && program.is_file() {
            Some(Shell { kind: ShellKind::Bash, program, relay: None, env: Vec::new() })
        } else {
            eprintln!("SKIP: Git Bash is not installed on this machine");
            None
        }
    }

    /// Test only: Git Bash running `kernel.bash` with the channel carried by the test relay,
    /// which exercises the bash kernel's own logic on this machine (bash 5.2, MSYS2). Needs a
    /// `pty-fixture.exe` that knows `relay`, named by `CK_TEST_RELAY_FIXTURE` (the build
    /// directory is shared by several checkouts, so a copy is the dependable way), or `auto`
    /// for the one next to this test's build directory (a builder of its own: built when
    /// console-pty is among the packages under test).
    pub fn git_bash_through_test_relay() -> Option<Shell> {
        let mut shell = Shell::git_bash()?;
        let fixture = std::env::var_os("CK_TEST_RELAY_FIXTURE")
            .and_then(|name| {
                if name == "auto" {
                    let exe = std::env::current_exe().ok()?;
                    Some(exe.parent()?.parent()?.join("pty-fixture.exe"))
                } else {
                    Some(PathBuf::from(name))
                }
            })
            .filter(|path| path.is_file());
        let Some(fixture) = fixture else {
            eprintln!("SKIP: CK_TEST_RELAY_FIXTURE does not name a pty-fixture.exe");
            return None;
        };
        shell.relay = Some(fixture);
        Some(shell)
    }
}

/// The test-only rcfile for [`Shell::git_bash_through_test_relay`]: starts the relay as a
/// coprocess, hands its descriptors to `kernel.bash` as the channel, and loads it.
fn relay_rcfile(kernel_bash: &Path) -> String {
    format!(
        "coproc __CK_TEST_RELAY {{ exec \"$CK_TEST_RELAY\" relay \"${{CONSOLE_KERNEL_CHANNEL%,*}}\" \"${{CONSOLE_KERNEL_CHANNEL#*,}}\"; }}\n\
         disown \"$__CK_TEST_RELAY_PID\"\n\
         unset CK_TEST_RELAY\n\
         CONSOLE_KERNEL_CHANNEL=\"${{__CK_TEST_RELAY[0]}},${{__CK_TEST_RELAY[1]}}\"\n\
         source '{}'\n",
        kernel_bash.display().to_string().replace('\\', "/")
    )
}

/// The first `name` (with `.exe` on Windows) on `PATH`.
fn on_path(name: &str) -> Option<PathBuf> {
    let file = if windows() { format!("{name}.exe") } else { name.to_owned() };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&file))
        .find(|candidate| candidate.is_file())
}

/// The pseudoterminal backend: the pinned ConPTY on Windows (skipped with a reason when it is
/// not installed), the POSIX pty elsewhere. `CK_CONPTY=inbox` chooses the ConPTY that ships
/// with Windows instead (an EC2 builder has no pinned build; spec §11.2 fallback).
pub fn backend() -> Option<PtyBackend> {
    let chosen = if std::env::var_os("CK_CONPTY").is_some_and(|v| v == "inbox") {
        PtyBackend::os_builtin()
    } else {
        PtyBackend::native_default()
    };
    match chosen {
        Ok(backend) => Some(backend),
        Err(error) => {
            let thread = std::thread::current();
            eprintln!("SKIP {}: {error}", thread.name().unwrap_or("?"));
            None
        }
    }
}

/// How a session's environment is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Home {
    /// A fresh temporary home: the test's own profiles and history.
    Hermetic,
    /// The machine user's real configuration, read as it is. Only for a session in which no
    /// command runs (so that no history file is written).
    Real,
}

/// What everything the terminal wrote is kept in.
#[derive(Default)]
struct Screen {
    bytes: Vec<u8>,
    ended: bool,
}

/// Everything the shell wrote to the channel, as `(when, line)`.
#[derive(Default)]
struct Lines {
    queue: VecDeque<(Instant, Vec<u8>)>,
    ended: bool,
}

struct Shared<T> {
    state: Mutex<T>,
    changed: Condvar,
}

impl<T> Shared<T> {
    fn new(value: T) -> Arc<Shared<T>> {
        Arc::new(Shared { state: Mutex::new(value), changed: Condvar::new() })
    }

    fn lock(&self) -> MutexGuard<'_, T> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Waits until `ready` holds, up to `timeout`; returns the guard and whether it held.
    fn wait_until(
        &self,
        timeout: Duration,
        mut ready: impl FnMut(&T) -> bool,
    ) -> (MutexGuard<'_, T>, bool) {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if ready(&state) {
                return (state, true);
            }
            let now = Instant::now();
            if now >= deadline {
                return (state, false);
            }
            state = self
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

/// A run that has started: its start marker has been seen.
#[derive(Debug, Clone)]
pub struct Started {
    /// The run's id.
    pub run_id: RunId,
    /// The run's token (kept to check that it never leaks).
    pub token: Token,
    /// Offset in the terminal stream right after the start marker.
    pub output_from: usize,
    /// Bytes of type-ahead the kernel discarded before the run.
    pub discarded: u64,
    /// From writing `run` to the channel to seeing the start marker (spec M-05).
    pub submit_to_running: Duration,
}

/// A finished run.
#[derive(Debug, Clone)]
pub struct Finished {
    /// The run as it started.
    pub started: Started,
    /// The bytes between the start and the end marker.
    pub output: Vec<u8>,
    /// The exit status in the end marker.
    pub exit: Option<i32>,
    /// The `finished` message's working directory.
    pub cwd: String,
    /// Offset right after the end marker.
    pub output_to: usize,
}

impl Finished {
    /// The run's output without VT sequences and carriage returns.
    pub fn text(&self) -> String {
        visible(&self.output)
    }
}

/// One shell session under test.
pub struct Kernel {
    /// The plan it was started from.
    pub plan: BootstrapPlan,
    /// The session's process, pseudoterminal, and containment.
    pub pty: Pty,
    input: Arc<Mutex<PtyWriter>>,
    screen: Arc<Shared<Screen>>,
    lines: Arc<Shared<Lines>>,
    to_shell: Mutex<Option<std::io::PipeWriter>>,
    /// The hello message.
    pub hello: ShellMessage,
    /// Terminal bytes before the hello marker: the start-up output.
    pub startup: Vec<u8>,
    /// Offset right after the hello marker.
    pub hello_end: usize,
    /// Every token issued so far (init and runs).
    pub tokens: Vec<Token>,
    /// The session's starting directory.
    pub work: PathBuf,
    /// The session's home directory (hermetic sessions: a temporary one).
    home: PathBuf,
    /// The names of the channel's pipe ends in the shell: the inherited pair (from host, to
    /// host) and, on Windows, the pair `rebind` moved the kernel to.
    pub channel_names: Vec<String>,
    _dirs: Vec<tempfile::TempDir>,
}

/// Options for starting a kernel.
pub struct Options<'a> {
    /// Real or hermetic home.
    pub home: Home,
    /// Writes the test's own startup files into the hermetic home before the start.
    pub setup: &'a dyn Fn(&Path),
    /// Extra arguments of the launch spec.
    pub args: Vec<String>,
    /// Extra variables for the session's environment.
    pub env: Vec<(String, String)>,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Options { home: Home::Hermetic, setup: &|_| {}, args: Vec::new(), env: Vec::new() }
    }
}

/// Where each PowerShell looks for its current-user, current-host profile under `home`.
pub fn powershell_profile(kind: ShellKind, home: &Path) -> PathBuf {
    match kind {
        ShellKind::WindowsPowerShell => {
            home.join("Documents\\WindowsPowerShell\\Microsoft.PowerShell_profile.ps1")
        }
        _ if windows() => home.join("Documents\\PowerShell\\Microsoft.PowerShell_profile.ps1"),
        _ => home.join(".config/powershell/Microsoft.PowerShell_profile.ps1"),
    }
}

/// The environment of a session (spec §6.7): this process's environment without Console's
/// own variables, without the agent's process-scope execution policy (so that PowerShell runs
/// under the machine's real policy, COMMON "execution policy"), without PowerShell's module
/// path (each PowerShell computes its own), and with a hermetic home where asked.
fn environment(home: Option<&Path>) -> Vec<(String, String)> {
    let dropped = |name: &str| {
        let upper = name.to_ascii_uppercase();
        upper.starts_with("CONSOLE_")
            || matches!(
                upper.as_str(),
                "PSEXECUTIONPOLICYPREFERENCE"
                    | "PSMODULEPATH"
                    | "HISTFILE"
                    | "PROMPT_COMMAND"
                    | "BASH_ENV"
                    | "ENV"
                    | "ZDOTDIR"
                    | "TERM"
                    | "COLORTERM"
                    | "TERM_PROGRAM"
            )
            || (home.is_some()
                && (matches!(upper.as_str(), "HOME" | "USERPROFILE" | "APPDATA" | "LOCALAPPDATA")
                    || upper.starts_with("XDG_CONFIG")
                    || matches!(
                        upper.as_str(),
                        "XDG_DATA_HOME" | "XDG_CACHE_HOME" | "XDG_STATE_HOME"
                    )))
    };
    let mut env: Vec<(String, String)> =
        std::env::vars().filter(|(name, _)| !dropped(name)).collect();
    env.push(("TERM".into(), "xterm-256color".into()));
    env.push(("COLORTERM".into(), "truecolor".into()));
    env.push(("TERM_PROGRAM".into(), "Console".into()));
    // No update check over the network from a test shell.
    env.push(("POWERSHELL_UPDATECHECK".into(), "Off".into()));
    env.push(("POWERSHELL_TELEMETRY_OPTOUT".into(), "1".into()));
    if let Some(home) = home {
        let text = |path: PathBuf| path.display().to_string();
        env.push(("HOME".into(), text(home.to_path_buf())));
        env.push(("HISTFILE".into(), text(home.join(".bash_history"))));
        if windows() {
            env.push(("USERPROFILE".into(), text(home.to_path_buf())));
            env.push(("APPDATA".into(), text(home.join("AppData\\Roaming"))));
            env.push(("LOCALAPPDATA".into(), text(home.join("AppData\\Local"))));
        }
    }
    env
}

impl Kernel {
    /// Starts `shell` with its kernel and waits for the hello marker and the first `ready`.
    /// Panics (fails the test) if the kernel does not come up, with what the terminal showed.
    pub fn start(shell: &Shell, backend: &PtyBackend, options: &Options<'_>) -> Kernel {
        Kernel::try_start(shell, backend, options, START_TIMEOUT).unwrap_or_else(|terminal| {
            panic!("no hello from {:?}. Terminal: {terminal}", shell.kind)
        })
    }

    /// Like [`Kernel::start`], but when no `hello` comes within `hello_within` the session is
    /// ended and what the terminal showed is returned instead.
    pub fn try_start(
        shell: &Shell,
        backend: &PtyBackend,
        options: &Options<'_>,
        hello_within: Duration,
    ) -> Result<Kernel, String> {
        let home_dir = tempfile::Builder::new().prefix("ck-home-").tempdir().expect("home");
        let work_dir = tempfile::Builder::new().prefix("ck-work-").tempdir().expect("work");
        let integration = tempfile::Builder::new().prefix("ck-int-").tempdir().expect("dir");
        let home = home_dir.path().to_path_buf();
        if windows() {
            for sub in ["AppData\\Roaming", "AppData\\Local", "Documents"] {
                std::fs::create_dir_all(home.join(sub)).expect("home layout");
            }
        }
        (options.setup)(&home);

        let (from_host_read, to_shell) = console_pty::anonymous_pipe().expect("pipe");
        let (from_shell, to_host_write) = console_pty::anonymous_pipe().expect("pipe");
        let inherited = vec![
            InheritedPipe::reader(from_host_read).expect("inheritable"),
            InheritedPipe::writer(to_host_write).expect("inheritable"),
        ];
        let names = ChannelNames {
            from_host: inherited[0].child_name(),
            to_host: inherited[1].child_name(),
        };
        let spec = LaunchSpec {
            env: ExecEnv::Host,
            program: shell.program.display().to_string(),
            args: options.args.clone(),
            cwd: None,
            env_overrides: Vec::new(),
            level: KernelLevel::Full,
        };
        let mut base = environment((options.home == Home::Hermetic).then_some(home.as_path()));
        base.extend(shell.env.iter().cloned());
        base.extend(options.env.iter().cloned());
        let mut plan = plan(&BootstrapRequest {
            spec: &spec,
            base_env: &base,
            channel: &names,
            integration_dir: integration.path(),
            // The test relay stands in for descriptors: bash then gets its POSIX plan.
            windows: windows() && shell.relay.is_none(),
        })
        .expect("a bootstrap plan");
        if let Some(relay) = &shell.relay {
            let wrapper = integration.path().join("test-relay.bash");
            std::fs::write(&wrapper, relay_rcfile(&integration.path().join("kernel.bash")))
                .expect("wrapper");
            plan.args[1] = wrapper.display().to_string();
            plan.env.push(("CK_TEST_RELAY".into(), relay.display().to_string()));
        }
        for file in &plan.files {
            let path = integration.path().join(&file.relative_path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(&path, &file.contents).expect("write plan file");
        }
        let spawn = SpawnSpec {
            program: OsString::from(&plan.program),
            args: plan.args.iter().map(OsString::from).collect(),
            cwd: Some(work_dir.path().to_path_buf()),
            env: plan.env.iter().map(|(k, v)| (OsString::from(k), OsString::from(v))).collect(),
            size: PtySize::new(120, 40),
        };
        let (pty, reader, writer) =
            Pty::spawn_inheriting(backend, &spawn, inherited).expect("spawn the shell");
        let input = Arc::new(Mutex::new(writer));
        let screen = Shared::new(Screen::default());
        capture_screen(reader, Arc::clone(&screen), Arc::clone(&input));
        let lines = Shared::new(Lines::default());
        // Windows: the first channel carries `hello` and `ready` and nothing else (k0 rebind);
        // its reader stops after them, which closes the host's end of that pipe.
        let rebind = windows() && shell.relay.is_none();
        capture_lines(from_shell, Arc::clone(&lines), rebind.then_some(2));

        let init = Token::generate().expect("token");
        let mut kernel = Kernel {
            plan,
            pty,
            input,
            screen,
            lines,
            to_shell: Mutex::new(Some(to_shell)),
            hello: ShellMessage::Ready { cwd: String::new() },
            startup: Vec::new(),
            hello_end: 0,
            tokens: vec![init.clone()],
            work: work_dir.path().to_path_buf(),
            home: home.clone(),
            channel_names: vec![names.from_host.clone(), names.to_host.clone()],
            _dirs: vec![home_dir, work_dir, integration],
        };
        kernel.send(&HostMessage::Init { token: init.clone() });
        let Some(hello) = kernel.next_message(hello_within) else {
            return Err(kernel.dump());
        };
        assert!(
            matches!(&hello, ShellMessage::Hello { level: KernelLevel::Full, protocol, .. } if protocol == "k0"),
            "{hello:?}"
        );
        kernel.hello = hello;
        // The hand-over waits for the in-band hello marker with the init token: the `hello`
        // message alone could come from anything that read the channel before the kernel did.
        let (at, end, _) = kernel
            .find_marker(
                0,
                START_TIMEOUT,
                |marker| matches!(marker, Marker::Hello { token } if token.matches(&init)),
            )
            .unwrap_or_else(|| panic!("no hello marker. Terminal: {}", kernel.dump()));
        kernel.startup = kernel.screen.lock().bytes[..at].to_vec();
        kernel.hello_end = end;
        let new_writer = rebind.then(|| kernel.rebind());
        // `ready` (first channel) and, after a rebind, `rebound` (new channel): the two travel
        // on different pipes, so in either order. No `rebound` within the timeout fails the
        // start (a host would run the session at another level).
        let (mut ready, mut rebound) = (false, new_writer.is_none());
        while !(ready && rebound) {
            match kernel.next_message(TIMEOUT) {
                Some(ShellMessage::Ready { .. }) if !ready => ready = true,
                Some(ShellMessage::Rebound) if !rebound => rebound = true,
                other => panic!("expected ready and rebound, got {other:?}"),
            }
        }
        if let Some(writer) = new_writer {
            // From now on the new channel; the host's end of the first one closes.
            *kernel.to_shell.lock().expect("lock") = Some(writer);
        }
        Ok(kernel)
    }

    /// k0 `rebind` (Windows): a second pair of pipes; the shell's ends handed to the kernel's
    /// process not inheritable; `rebind` on the first channel. Returns the host's write end of
    /// the new channel, to be used once `rebound` has come.
    fn rebind(&mut self) -> std::io::PipeWriter {
        let ShellMessage::Hello { pid: Some(pid), .. } = self.hello else {
            panic!("a Windows kernel says its process id in hello: {:?}", self.hello)
        };
        eprintln!("kernel process {pid}; process started by the host {}", self.pty.pid());
        let (from_host_read, to_shell) = console_pty::anonymous_pipe().expect("pipe");
        let (from_shell, to_host_write) = console_pty::anonymous_pipe().expect("pipe");
        let from_host = self
            .pty
            .hand_over(pid, InheritedPipe::reader(from_host_read).expect("pipe end"))
            .expect("hand the read end over");
        let to_host = self
            .pty
            .hand_over(pid, InheritedPipe::writer(to_host_write).expect("pipe end"))
            .expect("hand the write end over");
        capture_lines(from_shell, Arc::clone(&self.lines), None);
        self.channel_names.extend([from_host.clone(), to_host.clone()]);
        self.send(&HostMessage::Rebind { from_host, to_host });
        to_shell
    }

    /// The session's home directory (in a hermetic session, the temporary one the test's
    /// startup files are in).
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Writes one message to the shell, or returns the error writing it gave (a broken pipe
    /// when no reader is left).
    pub fn try_send(&self, message: &HostMessage) -> std::io::Result<()> {
        let mut guard = self.to_shell.lock().expect("lock");
        let pipe = guard.as_mut().expect("the channel is open");
        let line = message
            .encode()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
        pipe.write_all(line.as_bytes())?;
        pipe.flush()
    }

    /// Writes one message to the shell.
    pub fn send(&self, message: &HostMessage) {
        self.try_send(message).expect("write the channel");
    }

    /// The next message from the shell, decoded, or `None` on timeout or the end of the
    /// channel. A line that does not decode fails the test. Unknown messages are skipped (k0),
    /// and so is a second `hello`: a host accepts the first one only.
    pub fn next_message(&self, timeout: Duration) -> Option<ShellMessage> {
        loop {
            let (mut lines, _) = self.lines.wait_until(timeout, |l| !l.queue.is_empty() || l.ended);
            let (_, line) = lines.queue.pop_front()?;
            drop(lines);
            match ShellMessage::decode_bytes(&line) {
                Ok(ShellMessage::Hello { .. })
                    if matches!(self.hello, ShellMessage::Hello { .. }) =>
                {
                    eprintln!("ignored a second hello on the channel");
                }
                Ok(message) => return Some(message),
                // k0: a receiver ignores messages it does not know.
                Err(MessageError::Unknown) => {
                    eprintln!("ignored an unknown message on the channel");
                }
                Err(error) => panic!("bad message {}: {error}", printable(&line)),
            }
        }
    }

    /// Waits for the end of the channel (the shell closed its write end).
    pub fn channel_ended(&self, timeout: Duration) -> bool {
        self.lines.wait_until(timeout, |l| l.ended).1
    }

    /// Everything the terminal wrote so far.
    pub fn bytes(&self) -> Vec<u8> {
        self.screen.lock().bytes.clone()
    }

    /// Writes raw bytes to the terminal's input, as keys typed into a live cell.
    pub fn type_keys(&self, bytes: &[u8]) {
        let mut input = self.input.lock().expect("lock");
        input.write_all(bytes).expect("write the terminal");
        input.flush().expect("flush");
    }

    /// Finds the first marker for which `wanted` holds at or after `from`. Returns its start,
    /// the offset right after it, and the marker. Other OSC 7711 sequences are skipped: they
    /// are not boundaries.
    pub fn find_marker(
        &self,
        from: usize,
        timeout: Duration,
        mut wanted: impl FnMut(&Marker) -> bool,
    ) -> Option<(usize, usize, Marker)> {
        let mut found = None;
        let (guard, ok) = self.screen.wait_until(timeout, |screen| {
            for (at, end, marker) in scan(&screen.bytes, from) {
                if let Some(marker) = marker
                    && wanted(&marker)
                {
                    found = Some((at, end, marker));
                    return true;
                }
            }
            screen.ended
        });
        drop(guard);
        if ok { found } else { None }
    }

    /// Submits `text` and waits until the run has started.
    pub fn start_run(&mut self, text: &str) -> Started {
        self.start_run_for(|_| text.to_owned())
    }

    /// Submits the text `text_for` makes from the run's id, and waits until the run has
    /// started.
    pub fn start_run_for(&mut self, text_for: impl FnOnce(RunId) -> String) -> Started {
        let run_id = RunId::new();
        let text = &text_for(run_id);
        let token = Token::generate().expect("token");
        self.tokens.push(token.clone());
        let from = self.screen.lock().bytes.len();
        let sent = Instant::now();
        self.send(&HostMessage::Run { run_id, token: token.clone(), text: text.to_owned() });
        let (_, end, marker) = self
            .find_marker(from, TIMEOUT, |marker| {
                matches!(marker, Marker::Start { run_id: id, token: t, .. } if *id == run_id && t.matches(&token))
            })
            .unwrap_or_else(|| panic!("run {text:?} did not start. Terminal: {}", self.dump()));
        let submit_to_running = sent.elapsed();
        let Marker::Start { discarded, .. } = marker else { unreachable!("matched above") };
        Started { run_id, token, output_from: end, discarded, submit_to_running }
    }

    /// Waits for the end marker of `started` (and the `finished` and `ready` messages).
    pub fn finish_run(&mut self, started: Started, timeout: Duration) -> Finished {
        let (at, end, marker) = self
            .find_marker(started.output_from, timeout, |marker| {
                matches!(marker, Marker::End { run_id, token, .. } if *run_id == started.run_id && token.matches(&started.token))
            })
            .unwrap_or_else(|| panic!("the run did not end. Terminal: {}", self.dump()));
        let Marker::End { exit, .. } = marker else { unreachable!("matched above") };
        // An output marker (zsh) ends the shell's display of the command line: the run's own
        // output starts after it.
        let from = self
            .find_marker(started.output_from, Duration::ZERO, |marker| {
                matches!(marker, Marker::Output { run_id, token } if *run_id == started.run_id && token.matches(&started.token))
            })
            .map_or(started.output_from, |(o_at, o_end, _)| if o_at < at { o_end } else { started.output_from });
        let output = self.screen.lock().bytes[from..at].to_vec();
        if visible(&output).trim().is_empty()
            && std::env::var_os("CK_CONPTY").is_some_and(|v| v == "inbox")
        {
            // Evidence for K.md: where a run's output goes when the in-box ConPTY has none
            // between the markers.
            std::thread::sleep(Duration::from_millis(300));
            let after =
                self.screen.lock().bytes[end..].iter().take(400).copied().collect::<Vec<u8>>();
            eprintln!(
                "in-box ConPTY: empty run; 300 ms after its end marker: {}",
                printable(&after)
            );
        }
        // A `ready` before `finished` is a kernel that went idle again (Ctrl-C reached it while
        // it was idle): it says nothing about this run.
        let cwd = loop {
            match self.next_message(TIMEOUT) {
                Some(ShellMessage::Finished { run_id, exit: reported, cwd }) => {
                    assert_eq!(run_id, started.run_id);
                    assert_eq!(reported, exit, "finished and the end marker agree");
                    break cwd;
                }
                Some(ShellMessage::Ready { .. }) => {}
                Some(other) => panic!("expected finished, got {other:?}"),
                None => panic!("no finished message. Terminal: {}", self.dump()),
            }
        };
        match self.next_message(TIMEOUT) {
            Some(ShellMessage::Ready { .. }) => {}
            other => panic!("expected ready, got {other:?}"),
        }
        Finished { started, output, exit, cwd, output_to: end }
    }

    /// Runs `text` to its end.
    pub fn run(&mut self, text: &str) -> Finished {
        let started = self.start_run(text);
        self.finish_run(started, TIMEOUT)
    }

    /// Sends a request and returns the first reply.
    pub fn request(&self, message: &HostMessage) -> (ShellMessage, Duration) {
        let sent = Instant::now();
        self.send(message);
        let reply = self.next_message(TIMEOUT).expect("a reply");
        (reply, sent.elapsed())
    }

    /// The last 3000 bytes of the terminal, readable, for failure messages.
    pub fn dump(&self) -> String {
        let bytes = self.bytes();
        printable(&bytes[bytes.len().saturating_sub(3000)..])
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        let _ = self.pty.kill();
        let _ = self.pty.wait(TIMEOUT);
        let _ = self.pty.terminate();
        let ended = self.screen.wait_until(TIMEOUT, |screen| screen.ended).1;
        if !ended {
            eprintln!("the terminal output did not end within {TIMEOUT:?}");
        }
        if let Ok(Some(count)) = self.pty.process_count() {
            assert_eq!(count, 0, "a process of the session was left running");
        }
    }
}

/// The queries the harness answers with fixed replies, in place of an emulator: the two the
/// console host itself waits on (`docs/progress/spikes/E1.md` §3): the cursor position
/// (`CSI 6 n`; unanswered, a console call blocks for about half a second) and primary device
/// attributes (`CSI c`, sent at creation; unanswered, the console host swallows the program's
/// own first DA1 reply); and the device status report (`CSI 5 n` → `CSI 0 n`, "terminal OK"),
/// whose reply hands each run to fish's line reader (K.md, fish).
const QUERIES: [(&[u8], &[u8]); 3] =
    [(b"\x1b[6n", b"\x1b[1;1R"), (b"\x1b[c", b"\x1b[?1;2c"), (b"\x1b[5n", b"\x1b[0n")];

/// The replies to the queries in `bytes` that end after `new_from` (the bytes before it were
/// seen before), in order.
fn replies(bytes: &[u8], new_from: usize) -> Vec<&'static [u8]> {
    let mut found: Vec<(usize, &'static [u8])> = Vec::new();
    for (query, reply) in QUERIES {
        let mut at = 0;
        while let Some(offset) = find(&bytes[at..], query) {
            if at + offset + query.len() > new_from {
                found.push((at + offset, reply));
            }
            at += offset + query.len();
        }
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, reply)| reply).collect()
}

/// Reads the terminal to its end on a thread, answering the queries of [`QUERIES`], also those
/// in the start-up sequence the reader hands out separately.
fn capture_screen(
    mut reader: PtyReader,
    screen: Arc<Shared<Screen>>,
    input: Arc<Mutex<PtyWriter>>,
) {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        let mut answered = 0usize;
        loop {
            let n = reader.read(&mut buf).unwrap_or(0);
            let mut to_answer = replies(&reader.take_startup_noise(), 0);
            let mut state = screen.lock();
            if n == 0 {
                state.ended = true;
                screen.changed.notify_all();
                return;
            }
            state.bytes.extend_from_slice(&buf[..n]);
            // A query cut across two reads is found once: the window reaches back far enough
            // for the longest query, and only queries that end in the new bytes count.
            let from = answered.saturating_sub(3);
            to_answer.extend(replies(&state.bytes[from..], answered - from));
            answered = state.bytes.len();
            drop(state);
            screen.changed.notify_all();
            for reply in to_answer {
                if let Ok(mut input) = input.lock() {
                    let _ = input.write_all(reply).and_then(|()| input.flush());
                }
            }
        }
    });
}

/// Reads the channel line by line on a thread, with k0's bounded reader (bytes; a line longer
/// than `MAX_LINE` is skipped). With a `limit`, the thread stops after that many lines and
/// closes its end of the pipe (the first channel after a rebind); without one, it reads to the
/// end and marks the channel ended.
fn capture_lines(pipe: std::io::PipeReader, lines: Arc<Shared<Lines>>, limit: Option<usize>) {
    std::thread::spawn(move || {
        let mut reader = LineReader::new(BufReader::new(pipe));
        let mut count = 0;
        while let Ok(Some(line)) = reader.next_line() {
            let Ok(line) = line else {
                eprintln!("skipped a line longer than the limit on the channel");
                continue;
            };
            let mut state = lines.lock();
            state.queue.push_back((Instant::now(), line));
            drop(state);
            lines.changed.notify_all();
            count += 1;
            if limit == Some(count) {
                return;
            }
        }
        if limit.is_none() {
            lines.lock().ended = true;
            lines.changed.notify_all();
        }
    });
}

/// Every OSC 7711 at or after `from`: `(start, end, marker or None if it is not one)`. An
/// unterminated one at the end of the bytes is left for later.
pub fn scan(bytes: &[u8], from: usize) -> Vec<(usize, usize, Option<Marker>)> {
    let mut found = Vec::new();
    let mut at = from;
    while let Some(offset) = find(&bytes[at.min(bytes.len())..], INTRODUCER) {
        let start = at + offset;
        let payload_from = start + INTRODUCER.len();
        let rest = &bytes[payload_from..];
        let st = find(rest, b"\x1b\\").map(|n| (n, 2));
        let bel = rest.iter().position(|&b| b == 0x07).map(|n| (n, 1));
        let Some((len, terminator)) = [st, bel].into_iter().flatten().min_by_key(|(n, _)| *n)
        else {
            break;
        };
        let end = payload_from + len + terminator;
        let marker = Marker::parse_payload(&rest[..len]).ok();
        found.push((start, end, marker));
        at = end;
    }
    found
}

/// Position of the first `needle` in `haystack`.
pub fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// Text without VT sequences (CSI, OSC, other escapes) and without carriage returns.
pub fn visible(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            0x1b if bytes.get(i + 1) == Some(&b'[') => {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                i += 1;
            }
            0x1b if matches!(bytes.get(i + 1), Some(b']' | b'P' | b'_' | b'^')) => {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            // Character set designations (`ESC ( B`, which fish writes) and `ESC #` are three
            // bytes long.
            0x1b if matches!(bytes.get(i + 1), Some(b'(' | b')' | b'*' | b'+' | b'#')) => i += 3,
            0x1b => i += 2,
            b'\r' => i += 1,
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Bytes for humans: `\e` for ESC, `\a` for BEL, `\r`, `\n`, `\xNN`.
pub fn printable(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\x1b' => out.push_str("\\e"),
                '\x07' => out.push_str("\\a"),
                '\r' => out.push_str("\\r"),
                '\n' => out.push_str("\\n"),
                c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
                c => out.push(c),
            }
        }
        for byte in chunk.invalid() {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    out
}
