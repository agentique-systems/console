//! What the contract tests share: the backend under test, the fixture program, capturing a
//! session's output with timeouts, and looking at processes from the outside.
//!
//! The few things that differ per platform (how to see whether a process is alive, whether
//! the transport has processes of its own) are behind small functions here, so that the tests
//! themselves are the same code on every OS.

use std::ffi::OsString;
use std::io::Read;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use console_pty::{Pty, PtyBackend, PtyReader, PtySize, PtyWriter, SpawnSpec};

/// Generous bound for anything that should take milliseconds. No wait in this suite is
/// unbounded, so a broken adapter fails a test instead of hanging it. (nextest additionally
/// ends any test after two minutes, `.config/nextest.toml`.)
pub const TIMEOUT: Duration = Duration::from_secs(15);

/// The backend the daemon uses on this platform, or `None` (after printing why) if it is not
/// installed. On Windows that is the pinned ConPTY, checked against the pin; with
/// `CONSOLE_REQUIRE_PINNED_CONPTY=1` a missing pair fails the test instead of skipping it.
pub fn backend() -> Option<PtyBackend> {
    #[cfg(windows)]
    {
        use console_pty::conpty::ConptyBuild;
        let dir = crate::pinned::pinned_dir()?;
        let backend = PtyBackend::native_default().expect("the pinned ConPTY is installed");
        let PtyBackend::Conpty(api) = &backend;
        assert_eq!(
            api.build(),
            &ConptyBuild::Pinned { dir },
            "the default backend must be the verified pinned pair"
        );
        assert!(!backend.is_degraded());
        Some(backend)
    }
    #[cfg(unix)]
    {
        Some(PtyBackend::native_default().expect("the POSIX pty is always available"))
    }
}

/// Path of the fixture program built from `src/bin/pty_fixture.rs`.
pub fn fixture() -> OsString {
    OsString::from(env!("CARGO_BIN_EXE_pty-fixture"))
}

/// The smallest environment the fixture runs with: nothing, except `SystemRoot` on Windows,
/// without which system libraries may fail to initialize.
pub fn base_env() -> Vec<(OsString, OsString)> {
    let mut env = Vec::new();
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").expect("SystemRoot is set on Windows");
        env.push((OsString::from("SystemRoot"), root));
    }
    env
}

/// The spec that runs the fixture with `args` in an 80x24 terminal.
pub fn spec(args: &[&str]) -> SpawnSpec {
    SpawnSpec {
        program: fixture(),
        args: args.iter().map(OsString::from).collect(),
        cwd: None,
        env: base_env(),
        size: PtySize::new(80, 24),
    }
}

/// A running session whose output is being captured.
pub struct Session {
    pub pty: Pty,
    pub input: PtyWriter,
    pub out: Capture,
}

/// Starts `spec` and begins capturing its output.
pub fn start_spec(backend: &PtyBackend, spec: &SpawnSpec) -> Session {
    let (pty, reader, input) = Pty::spawn(backend, spec).expect("spawn the fixture");
    Session { pty, input, out: Capture::start(reader) }
}

/// Starts the fixture with `args` and begins capturing its output.
pub fn start(backend: &PtyBackend, args: &[&str]) -> Session {
    start_spec(backend, &spec(args))
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// Everything `read` returned, in order.
    bytes: Vec<u8>,
    /// Everything `take_startup_noise` returned.
    noise: Vec<u8>,
    /// `read` returned `Ok(0)`.
    ended: bool,
    /// After the first `Ok(0)`, further reads returned `Ok(0)` as well.
    end_is_final: bool,
    /// `read` returned an error (which the contract forbids at the end of the output).
    error: Option<String>,
}

/// Reads a [`PtyReader`] to its end on a background thread, the way the daemon's reader
/// thread does, and lets tests wait, with a timeout, for bytes to show up.
#[derive(Clone)]
pub struct Capture {
    shared: Arc<Shared>,
}

impl Capture {
    pub fn start(mut reader: PtyReader) -> Capture {
        let shared =
            Arc::new(Shared { state: Mutex::new(State::default()), changed: Condvar::new() });
        let thread_shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let read = reader.read(&mut buf);
                let noise = reader.take_startup_noise();
                // After the end, the end again: two more reads must not block or fail.
                let end_is_final =
                    matches!(read, Ok(0)) && (0..2).all(|_| matches!(reader.read(&mut buf), Ok(0)));
                let mut state = thread_shared.state.lock().unwrap();
                state.noise.extend_from_slice(&noise);
                let done = match read {
                    Ok(0) => {
                        state.ended = true;
                        state.end_is_final = end_is_final;
                        true
                    }
                    Ok(n) => {
                        state.bytes.extend_from_slice(&buf[..n]);
                        false
                    }
                    Err(error) => {
                        state.error = Some(error.to_string());
                        true
                    }
                };
                thread_shared.changed.notify_all();
                if done {
                    return;
                }
            }
        });
        Capture { shared }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().unwrap()
    }

    /// Everything read so far (without the start-up noise).
    pub fn snapshot(&self) -> Vec<u8> {
        self.state().bytes.clone()
    }

    /// The start-up noise the reader has handed out so far.
    pub fn noise(&self) -> Vec<u8> {
        self.state().noise.clone()
    }

    /// The error the reader returned, if it ever returned one.
    pub fn error(&self) -> Option<String> {
        self.state().error.clone()
    }

    /// Whether, after the end of the output, further reads reported the end again.
    pub fn end_is_final(&self) -> bool {
        self.state().end_is_final
    }

    /// Waits until `needle` appears at or after byte offset `from`; returns where it starts.
    pub fn wait_for_from(&self, needle: &[u8], from: usize, timeout: Duration) -> Option<usize> {
        let deadline = Instant::now() + timeout;
        let mut searched = from;
        let mut state = self.state();
        loop {
            if let Some(at) = find(&state.bytes[searched.min(state.bytes.len())..], needle) {
                return Some(searched + at);
            }
            // Everything except a possible partial match at the tail has been ruled out.
            searched = searched.max(state.bytes.len().saturating_sub(needle.len() - 1));
            let now = Instant::now();
            if state.ended || state.error.is_some() || now >= deadline {
                return None;
            }
            state = self.shared.changed.wait_timeout(state, deadline - now).unwrap().0;
        }
    }

    /// Waits for `needle` with the suite's timeout; a miss fails the test and shows what did
    /// arrive.
    pub fn expect(&self, needle: &str) -> usize {
        self.expect_from(needle, 0)
    }

    /// Like [`expect`](Self::expect), searching from byte offset `from`.
    pub fn expect_from(&self, needle: &str, from: usize) -> usize {
        self.wait_for_from(needle.as_bytes(), from, TIMEOUT).unwrap_or_else(|| {
            panic!(
                "{needle:?} did not arrive within {TIMEOUT:?} (reader error: {:?}). Output: {}",
                self.error(),
                self.dump()
            )
        })
    }

    /// Waits until the reader has reported the end of the output with `Ok(0)`. An error from
    /// the reader is not the end: it fails the test.
    pub fn wait_end(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.state();
        loop {
            if let Some(error) = &state.error {
                panic!("the reader must end with Ok(0), not with an error: {error}");
            }
            if state.ended {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            state = self.shared.changed.wait_timeout(state, deadline - now).unwrap().0;
        }
    }

    /// Waits for the fixture's report `tag` (lines `TAG:<hex>` closed by a line `TAG.`) and
    /// returns the bytes it carries.
    pub fn report(&self, tag: &str) -> Vec<u8> {
        let end = self.expect(&format!("{tag}.\r\n"));
        let out = self.snapshot();
        let text = String::from_utf8_lossy(&out[..end]);
        let prefix = format!("{tag}:");
        let mut bytes = Vec::new();
        for line in text.split('\n') {
            // The first line of a report need not start a line of the stream: a program that
            // ran before the fixture (cmd.exe sets a window title) may have written in front.
            let line = line.trim_end_matches('\r');
            if let Some(at) = line.rfind(&prefix) {
                let hex = &line[at + prefix.len()..];
                bytes.extend(decode_hex(hex).unwrap_or_else(|| panic!("bad report line {line:?}")));
            }
        }
        bytes
    }

    /// The captured output in readable form, for failure messages (the last 4000 bytes).
    pub fn dump(&self) -> String {
        let out = self.snapshot();
        printable(&out[out.len().saturating_sub(4000)..])
    }
}

/// Position of the first occurrence of `needle` in `haystack`.
pub fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// Renders bytes for humans: `\e` for ESC, `\a` for BEL, `\r`, `\n`, `\xNN` for the rest.
pub fn printable(bytes: &[u8]) -> String {
    let mut out = String::new();
    for &byte in bytes {
        match byte {
            0x1b => out.push_str("\\e"),
            0x07 => out.push_str("\\a"),
            b'\r' => out.push_str("\\r"),
            b'\n' => out.push_str("\\n"),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7e => out.push(byte as char),
            _ => out.push_str(&format!("\\x{byte:02x}")),
        }
    }
    out
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
}

/// The number after `<<NAME ` in the output, for example the pid in `<<GRANDCHILD 1234>>`.
pub fn number_after(out: &Capture, name: &str) -> u32 {
    let marker = format!("<<{name} ");
    let at = out.expect(&marker) + marker.len();
    out.expect_from(">>", at);
    let bytes = out.snapshot();
    let digits: String =
        bytes[at..].iter().take_while(|b| b.is_ascii_digit()).map(|&b| char::from(b)).collect();
    digits.parse().unwrap_or_else(|_| panic!("no number after {marker:?}: {}", out.dump()))
}

/// A look at one process from the outside, to see it disappear.
pub struct Probe {
    #[cfg(windows)]
    handle: std::os::windows::io::OwnedHandle,
    #[cfg(unix)]
    pid: rustix::process::Pid,
}

impl Probe {
    /// Starts watching a process, or returns `None` if there is no such process.
    #[cfg(windows)]
    pub fn open(pid: u32) -> Option<Probe> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};

        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        };
        // SAFETY: no preconditions; a returned handle is open and owned by nobody else. The
        // handle also keeps the pid from being reused while this probe exists.
        let handle = unsafe {
            let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
            OwnedHandle::from_raw_handle(OpenProcess(access, false, pid).ok()?.0)
        };
        let probe = Probe { handle };
        (!probe.is_gone()).then_some(probe)
    }

    /// Whether the process has ended.
    #[cfg(windows)]
    pub fn is_gone(&self) -> bool {
        use std::os::windows::io::AsRawHandle;

        use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: the handle is open and has SYNCHRONIZE access.
        unsafe { WaitForSingleObject(HANDLE(self.handle.as_raw_handle()), 0) == WAIT_OBJECT_0 }
    }

    /// Starts watching a process, or returns `None` if there is no such process.
    #[cfg(unix)]
    pub fn open(pid: u32) -> Option<Probe> {
        let pid = rustix::process::Pid::from_raw(i32::try_from(pid).ok()?)?;
        let probe = Probe { pid };
        (!probe.is_gone()).then_some(probe)
    }

    /// Whether the process has ended **and has been reaped**: a zombie still counts as
    /// present, which is what "nothing is left behind" has to mean on POSIX.
    #[cfg(unix)]
    pub fn is_gone(&self) -> bool {
        rustix::process::test_kill_process(self.pid) == Err(rustix::io::Errno::SRCH)
    }

    /// Waits until the process has ended.
    pub fn wait_gone(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.is_gone() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Processes the transport itself runs for this test process, as `(pid, name)`: console
/// hosts (`OpenConsole.exe`, `conhost.exe`) on Windows, one per pseudoconsole. A POSIX pty
/// has none. Other processes on the machine are not counted.
#[cfg(windows)]
pub fn transport_processes() -> Vec<(u32, String)> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let me = std::process::id();
    // SAFETY: no preconditions; the snapshot handle is owned and closed by OwnedHandle.
    let snapshot = unsafe {
        let raw = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).expect("process snapshot");
        OwnedHandle::from_raw_handle(raw.0)
    };
    let snapshot_handle = HANDLE(snapshot.as_raw_handle());
    let mut entry =
        PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut hosts = Vec::new();
    // SAFETY: the snapshot handle is open and `entry.dwSize` is set, as the API requires.
    let mut more = unsafe { Process32FirstW(snapshot_handle, &mut entry) }.is_ok();
    while more {
        let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
        if entry.th32ParentProcessID == me
            && (name.eq_ignore_ascii_case("OpenConsole.exe")
                || name.eq_ignore_ascii_case("conhost.exe"))
        {
            hosts.push((entry.th32ProcessID, name));
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot_handle, &mut entry) }.is_ok();
    }
    hosts
}

/// See the Windows variant: a POSIX pty runs no process of its own.
#[cfg(unix)]
pub fn transport_processes() -> Vec<(u32, String)> {
    Vec::new()
}

/// Waits until the transport runs exactly `count` processes for this test process.
pub fn wait_for_transport_processes(count: usize, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if transport_processes().len() == count {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether two paths name the same existing file or directory.
pub fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}
