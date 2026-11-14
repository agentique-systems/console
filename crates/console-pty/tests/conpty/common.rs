//! Shared helpers: locating the builds, spawning the fixture, capturing output with timeouts,
//! and looking at the process table.

use std::ffi::OsString;
use std::io::Read;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use console_pty::conpty::{
    ConptyApi, ConptyBuild, ConptySession, InputWriter, OutputReader, SpawnConfig,
};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::core::PWSTR;

/// Generous bound for anything that should take milliseconds. No wait in this suite is
/// unbounded, so a misbehaving build fails a test instead of hanging it.
pub const TIMEOUT: Duration = Duration::from_secs(15);

/// The two ConPTY builds every measurement runs against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    /// The pinned side-by-side pair (ADR-015).
    Pinned,
    /// Whatever ships with this Windows build.
    Inbox,
}

impl Which {
    pub fn name(self) -> &'static str {
        match self {
            Which::Pinned => "pinned",
            Which::Inbox => "inbox",
        }
    }
}

/// Declares `<name>::pinned` and `<name>::inbox` tests that run `$body(which, &api)`.
/// Without the pinned build installed, the pinned variant prints a visible skip reason, or
/// fails when `CONSOLE_REQUIRE_PINNED_CONPTY=1` (see [`pinned_dir`]).
macro_rules! both_builds {
    ($name:ident, $body:path) => {
        mod $name {
            use crate::common::Which;

            #[test]
            fn pinned() {
                if let Some(api) = crate::common::api(Which::Pinned) {
                    $body(Which::Pinned, &api);
                }
            }

            #[test]
            fn inbox() {
                if let Some(api) = crate::common::api(Which::Inbox) {
                    $body(Which::Inbox, &api);
                }
            }
        }
    };
}
pub(crate) use both_builds;

/// Path of the fixture program built from `src/bin/conpty_fixture.rs`.
pub fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_conpty-fixture"))
}

/// The directory of the pinned pair, if `cargo xtask conpty` has installed it. The files are
/// checked against the pin, so a test can never mistake some other build for the pinned one.
///
/// Without the pair this prints a visible skip reason and returns `None`; with
/// `CONSOLE_REQUIRE_PINNED_CONPTY=1` it fails the test instead (`tests/shared/pinned.rs`).
pub fn pinned_dir() -> Option<PathBuf> {
    crate::pinned::pinned_dir()
}

/// The Windows builds whose in-box console host the recorded in-box findings were measured
/// on: Windows 10 2004 to 22H2 share one `conhost.exe` (file version 10.0.19041.x; measured
/// on build 19045, ADR-015).
pub const INBOX_MEASURED_BUILDS: std::ops::RangeInclusive<u32> = 19_041..=19_045;

/// Extracts the build number from the output of `cmd /c ver`, for example
/// `Microsoft Windows [Version 10.0.19045.6466]` gives 19045.
pub fn parse_ver(text: &str) -> Option<u32> {
    let inside = text.split('[').nth(1)?.split(']').next()?;
    let version = inside.split_whitespace().last()?;
    version.split('.').nth(2)?.parse().ok()
}

/// The build number of the running Windows (19045 for Windows 10 22H2), or `None` if it
/// cannot be determined.
pub fn os_build() -> Option<u32> {
    static BUILD: OnceLock<Option<u32>> = OnceLock::new();
    *BUILD.get_or_init(|| {
        let cmd = Path::new(&std::env::var_os("SystemRoot")?).join("System32").join("cmd.exe");
        // CREATE_NO_WINDOW: a test process without a console must not make Windows open a
        // console window for `cmd.exe` (the machine is in use; nothing may take the focus).
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let output = std::process::Command::new(cmd)
            .args(["/d", "/c", "ver"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        parse_ver(&String::from_utf8_lossy(&output.stdout))
    })
}

/// Whether the in-box findings recorded in ADR-015 are expected to hold on Windows `build`.
pub fn inbox_findings_hold_on(build: Option<u32>) -> bool {
    build.is_some_and(|build| INBOX_MEASURED_BUILDS.contains(&build))
}

/// Review follow-up 3 of WP M1-07: assertions about what the **in-box** ConPTY does are a
/// record of one console host. On any other Windows build they do not apply: the measurement
/// still runs and is recorded, but `what` is not asserted, and the reason is printed.
pub fn inbox_findings_apply(what: &str) -> bool {
    let build = os_build();
    if inbox_findings_hold_on(build) {
        return true;
    }
    let thread = std::thread::current();
    eprintln!(
        "SKIP {}: {what} was measured for the in-box ConPTY of Windows builds {}..={}; this is          build {}. The measurement is recorded but not asserted. Re-measure and extend ADR-015.",
        thread.name().unwrap_or("<unnamed test>"),
        INBOX_MEASURED_BUILDS.start(),
        INBOX_MEASURED_BUILDS.end(),
        build.map_or_else(|| "unknown".to_owned(), |build| build.to_string()),
    );
    false
}

/// Loads the function table of a build, or returns `None` (after printing why) if the pinned
/// build is not installed.
pub fn api(which: Which) -> Option<ConptyApi> {
    let build = match which {
        Which::Pinned => ConptyBuild::Pinned { dir: pinned_dir()? },
        Which::Inbox => ConptyBuild::Inbox,
    };
    Some(ConptyApi::load(&build).unwrap_or_else(|e| panic!("cannot load {build:?}: {e}")))
}

/// A fixture process running in a session, with its output being captured.
pub struct Pty {
    pub session: ConptySession,
    pub input: InputWriter,
    pub cap: Capture,
}

/// The spawn configuration for the fixture with `args`, 80x24.
pub fn fixture_config(args: &[&str]) -> SpawnConfig {
    let mut cfg = SpawnConfig::new(fixture());
    cfg.args = args.iter().map(OsString::from).collect();
    cfg
}

/// Starts the fixture with `args` in an 80x24 session and begins capturing its output.
pub fn spawn_fixture(api: &ConptyApi, args: &[&str]) -> Pty {
    let (session, reader, input) =
        ConptySession::spawn(api, &fixture_config(args)).expect("spawn the fixture");
    Pty { session, input, cap: Capture::start(reader) }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    bytes: Vec<u8>,
    eof: bool,
}

/// Reads an [`OutputReader`] to the end on a background thread and lets tests wait, with a
/// timeout, for bytes to show up.
#[derive(Clone)]
pub struct Capture {
    shared: Arc<Shared>,
}

impl Capture {
    pub fn start(mut reader: OutputReader) -> Capture {
        let shared =
            Arc::new(Shared { state: Mutex::new(State::default()), changed: Condvar::new() });
        let thread_shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = reader.read(&mut buf).unwrap_or(0);
                let mut state = thread_shared.state.lock().unwrap();
                if n == 0 {
                    state.eof = true;
                } else {
                    state.bytes.extend_from_slice(&buf[..n]);
                }
                thread_shared.changed.notify_all();
                if n == 0 {
                    return;
                }
            }
        });
        Capture { shared }
    }

    /// Everything captured so far.
    pub fn snapshot(&self) -> Vec<u8> {
        self.shared.state.lock().unwrap().bytes.clone()
    }

    /// Waits until `needle` appears at or after byte offset `from`; returns where it starts.
    pub fn wait_for_from(&self, needle: &[u8], from: usize, timeout: Duration) -> Option<usize> {
        let deadline = Instant::now() + timeout;
        let mut searched = from;
        let mut state = self.shared.state.lock().unwrap();
        loop {
            if let Some(at) = find(&state.bytes[searched.min(state.bytes.len())..], needle) {
                return Some(searched + at);
            }
            // Everything except a possible partial match at the tail has been ruled out.
            searched = searched.max(state.bytes.len().saturating_sub(needle.len() - 1));
            let now = Instant::now();
            if state.eof || now >= deadline {
                return None;
            }
            state = self.shared.changed.wait_timeout(state, deadline - now).unwrap().0;
        }
    }

    /// Waits until `needle` appears anywhere in the output.
    pub fn wait_for(&self, needle: &[u8], timeout: Duration) -> Option<usize> {
        self.wait_for_from(needle, 0, timeout)
    }

    /// Like [`wait_for`](Self::wait_for) with the suite's default timeout, but a miss fails the
    /// test and shows what did arrive.
    pub fn expect(&self, needle: &str) -> usize {
        self.wait_for(needle.as_bytes(), TIMEOUT).unwrap_or_else(|| {
            panic!("{needle:?} did not arrive within {TIMEOUT:?}. Output: {}", self.dump())
        })
    }

    /// Waits until the console host has closed the output pipe.
    pub fn wait_eof(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.state.lock().unwrap();
        while !state.eof {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            state = self.shared.changed.wait_timeout(state, deadline - now).unwrap().0;
        }
        true
    }

    /// Waits until no byte has arrived for `quiet` (or `max` has passed, or the stream ended).
    pub fn settle(&self, quiet: Duration, max: Duration) {
        let deadline = Instant::now() + max;
        let mut state = self.shared.state.lock().unwrap();
        loop {
            let before = state.bytes.len();
            let wait = quiet.min(deadline.saturating_duration_since(Instant::now()));
            if state.eof || wait.is_zero() {
                return;
            }
            let (next, result) = self.shared.changed.wait_timeout(state, wait).unwrap();
            state = next;
            if result.timed_out() && state.bytes.len() == before {
                return;
            }
        }
    }

    /// The captured output in readable form, for failure messages.
    pub fn dump(&self) -> String {
        printable(&self.snapshot())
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

/// Records a measurement for the spike report: printed, and written to
/// `<target>/tmp/conpty-measure/<key>.<build>.txt`.
pub fn measure(which: Which, key: &str, value: &str) {
    eprintln!("MEASURE [{}] {key}: {value}", which.name());
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("conpty-measure");
    std::fs::create_dir_all(&dir).expect("create the measurement directory");
    std::fs::write(dir.join(format!("{key}.{}.txt", which.name())), value)
        .expect("write the measurement");
}

/// Milliseconds with one decimal, for measurements.
pub fn ms(duration: Duration) -> String {
    format!("{:.1} ms", duration.as_secs_f64() * 1000.0)
}

/// Console-host processes (`OpenConsole.exe`, `conhost.exe`) that are direct children of this
/// test process, as `(pid, image name)`. Every pseudoconsole this process creates has exactly
/// one. Other processes on the machine are not counted, so concurrent work cannot disturb it.
pub fn host_children() -> Vec<(u32, String)> {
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

/// Fails unless this process has no console-host child.
pub fn assert_no_hosts(context: &str) {
    let hosts = host_children();
    assert!(hosts.is_empty(), "{context}: {hosts:?}");
}

/// Waits until this process has exactly `count` console-host children.
pub fn wait_for_host_count(count: usize, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if host_children().len() == count {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// An open handle to some process, for checking on processes the session does not own.
pub struct Process(OwnedHandle);

impl Process {
    /// Opens a running process by id.
    pub fn open(pid: u32) -> Option<Process> {
        // SAFETY: no preconditions; a returned handle is open and owned by nobody else.
        unsafe {
            let handle =
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid)
                    .ok()?;
            Some(Process(OwnedHandle::from_raw_handle(handle.0)))
        }
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }

    /// Waits for the process to exit and returns its exit code, or `None` on timeout.
    pub fn wait(&self, timeout: Duration) -> Option<u32> {
        // SAFETY: the handle is open and has SYNCHRONIZE access.
        if unsafe { WaitForSingleObject(self.handle(), timeout.as_millis() as u32) }
            != WAIT_OBJECT_0
        {
            return None;
        }
        let mut code = 0u32;
        // SAFETY: the handle is open and `code` is a valid out-pointer.
        unsafe { GetExitCodeProcess(self.handle(), &mut code) }.expect("exit code");
        Some(code)
    }

    /// Full path of the process's executable.
    pub fn image(&self) -> PathBuf {
        let mut buf = vec![0u16; 32_768];
        let mut len = buf.len() as u32;
        // SAFETY: the handle is open; `buf` is writable for `len` UTF-16 units.
        unsafe {
            QueryFullProcessImageNameW(
                self.handle(),
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        }
        .expect("process image name");
        PathBuf::from(OsString::from_wide(&buf[..len as usize]))
    }
}

/// Whether two paths name the same existing file.
pub fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}
