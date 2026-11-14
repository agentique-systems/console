//! Tests for `console_platform::control` (spec §6.7, §11.4) with real control events.
//!
//! # Safety of the machine
//!
//! A console control event reaches every process attached to the console it is generated on.
//! The console of the session that runs these tests is shared with people and other builds,
//! so **no event is ever generated there**:
//!
//! * the test process itself never generates an event and never signals anything but its own
//!   helper;
//! * an event is generated only by a helper process, for itself, on a console of its own that
//!   has no window: either one that Windows creates for `CREATE_NO_WINDOW`, or a pseudoconsole
//!   that the test creates;
//! * before every generated event the helper checks that it is the **only** process attached
//!   to its console and that the console has no visible window; otherwise it refuses and
//!   exits (`EXIT_REFUSED`);
//! * the test process installs a handler of its own that counts what it receives, and every
//!   test asserts that the count is still zero;
//! * one test generates nothing and proves the premise by enumeration: the helper is alone on
//!   its console, and neither the helper nor its console host owns a visible window or the
//!   foreground. Only processes that the test holds a handle to are looked at: the helper,
//!   and console hosts that are found as its children (or as children of the test process,
//!   for a pseudoconsole) while the parent's handle is open, that are not older than their
//!   parent, and that are pinned by a handle before they are trusted. Nothing is ever acted
//!   on by process ID, and no chain of parent links is followed.
//!
//! On Linux and macOS a signal is sent to the helper's process ID only, while the test still
//! owns the helper as its unreaped child.
//!
//! # What is generated, and what is not
//!
//! | Event | How | Where |
//! |---|---|---|
//! | Ctrl-Break, Ctrl-C | `GenerateConsoleCtrlEvent(…, 0)` by the helper | its `CREATE_NO_WINDOW` console |
//! | Ctrl-C | the byte `0x03` typed into the pseudoconsole | the helper's pseudoconsole |
//! | Close | `ClosePseudoConsole` | the helper's pseudoconsole |
//! | Close by closing a console **window** | not generated: it needs a window on the desktop | — |
//! | Logoff, shutdown | not generated: they cannot be produced for one process | — |
//!
//! The last two reach the same routine as the others; its mapping and its blocking are covered
//! by the unit tests of the module, which call the routine directly.
//!
//! The helpers report through a file, one line per fact.

mod proc;

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use console_platform::control::{ControlEvent, ControlHandler};

/// Names the report file of a helper.
const REPORT_ENV: &str = "CONSOLE_PLATFORM_TEST_REPORT";
/// The helper did what its role says.
const EXIT_OK: i32 = 42;
/// The helper found something wrong.
const EXIT_FAILED: i32 = 3;
/// The helper is not alone on a windowless console and generated nothing.
#[cfg(windows)]
const EXIT_REFUSED: i32 = 97;
/// Generous: the machine may be busy with builds.
const LONG: Duration = Duration::from_secs(30);
/// How long the blocking callback of the `pty-block` helper blocks.
#[cfg(windows)]
const BLOCK_TIME: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------------------------
// The test process
// ---------------------------------------------------------------------------------------

/// Events that reached the test process itself. Must stay zero.
static PARENT_EVENTS: AtomicUsize = AtomicUsize::new(0);

/// Installs the counting handler in the test process, once.
fn watch_parent() {
    static HANDLER: OnceLock<ControlHandler> = OnceLock::new();
    HANDLER.get_or_init(|| {
        ControlHandler::install(|_| {
            PARENT_EVENTS.fetch_add(1, Ordering::SeqCst);
        })
        .expect("install the handler of the test process")
    });
}

/// Nothing that a helper generated may have reached the test process.
fn assert_parent_untouched() {
    // Events are delivered asynchronously: give a stray one time to show up.
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(PARENT_EVENTS.load(Ordering::SeqCst), 0, "an event reached the test process");
}

/// The report file of one helper.
struct Report {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Report {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("report.txt");
        Self { _dir: dir, path }
    }

    /// Every line the helper has reported so far.
    fn lines(&self) -> Vec<String> {
        let text = std::fs::read(&self.path).unwrap_or_default();
        String::from_utf8_lossy(&text).lines().filter_map(proc::marked).map(str::to_owned).collect()
    }

    #[cfg(windows)]
    fn has(&self, line: &str) -> bool {
        self.lines().iter().any(|reported| reported == line)
    }

    /// Waits for a line that starts with `prefix`.
    #[track_caller]
    fn wait_for(&self, prefix: &str) -> String {
        match proc::wait_for_marked_line(&self.path, prefix, LONG) {
            Some(line) => line,
            None => panic!("no line {prefix:?} from the helper; it reported {:#?}", self.lines()),
        }
    }

    /// The helper did not report a failure, and did not refuse to run.
    #[track_caller]
    fn assert_clean(&self) {
        let lines = self.lines();
        let bad = |line: &&String| line.starts_with("fail") || line.starts_with("refused");
        assert!(lines.iter().filter(bad).count() == 0, "the helper reported {lines:#?}");
    }
}

// ---------------------------------------------------------------------------------------
// The helper process
// ---------------------------------------------------------------------------------------

/// Appends one line to the helper's report.
fn report(text: impl AsRef<str>) {
    let path = std::env::var_os(REPORT_ENV).expect("the helper has a report file");
    let line = format!("{}{}\n", proc::MARK, text.as_ref());
    let mut file = File::options().append(true).create(true).open(path).expect("open report");
    file.write_all(line.as_bytes()).expect("write report");
}

/// Reports a failure and ends the helper.
fn fail(text: impl AsRef<str>) -> ! {
    report(format!("fail {}", text.as_ref()));
    std::process::exit(EXIT_FAILED)
}

/// Waits for the next event that the helper's callback forwarded, and checks it.
fn expect_event(events: &mpsc::Receiver<ControlEvent>, expected: ControlEvent) {
    match events.recv_timeout(LONG) {
        Ok(event) if event == expected => {}
        other => fail(format!("expected {expected:?}, got {other:?}")),
    }
}

/// A handler that reports every event as `<tag> <event>` and forwards it to `events`.
fn install_reporting(tag: &'static str, events: &mpsc::Sender<ControlEvent>) -> ControlHandler {
    let events = events.clone();
    ControlHandler::install(move |event| {
        report(format!("{tag} {event:?}"));
        let _ = events.send(event);
    })
    .unwrap_or_else(|error| fail(format!("install: {error}")))
}

/// What a second install reports while a handler is alive.
fn second_install() -> String {
    match ControlHandler::install(|_| {}) {
        Ok(_) => "second Ok".to_owned(),
        Err(error) => format!("second {:?}", error.kind()),
    }
}

/// The helper side of the tests: this binary re-executed in a role.
#[test]
fn helper_entry() {
    let Some(role) = proc::role() else { return };
    #[cfg(windows)]
    windows_helper::run(&role);
    #[cfg(unix)]
    unix_helper::run(&role);
}

// ---------------------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------------------

#[cfg(windows)]
mod windows_helper {
    //! The roles a helper process plays on Windows.

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use console_platform::control::{CLOSE_GRACE, ControlEvent, ControlHandler};
    use windows::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, GenerateConsoleCtrlEvent, GetConsoleProcessList,
        GetConsoleWindow, SetConsoleCtrlHandler,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsWindowVisible};

    use super::{
        EXIT_FAILED, EXIT_OK, EXIT_REFUSED, LONG, expect_event, fail, install_reporting, report,
        second_install,
    };

    /// The processes attached to this process's console: how many, and the first few.
    fn console_processes() -> (u32, [u32; 8]) {
        let mut pids = [0u32; 8];
        // SAFETY: `pids` is a writable buffer; the function fills at most its length and
        // returns the number of attached processes, or 0 when there is no console.
        let count = unsafe { GetConsoleProcessList(&mut pids) };
        (count, pids)
    }

    /// The interlock (see the file documentation): returns only when this process is the one
    /// and only process on its console, and the console has no visible window and no focus.
    /// Otherwise the helper ends without having generated anything.
    fn require_private_console() {
        let (count, pids) = console_processes();
        // SAFETY: no arguments; returns the console's window or null.
        let window = unsafe { GetConsoleWindow() };
        // SAFETY: `window` is a window handle or null; both are accepted.
        let visible = !window.is_invalid() && unsafe { IsWindowVisible(window) }.as_bool();
        // SAFETY: no arguments; returns the foreground window or null.
        let focused = !window.is_invalid() && unsafe { GetForegroundWindow() } == window;
        let alone = count == 1 && pids[0] == std::process::id();
        if !alone || visible || focused {
            report(format!(
                "refused count={count} pids={pids:?} window={} visible={} focused={}",
                u8::from(!window.is_invalid()),
                u8::from(visible),
                u8::from(focused)
            ));
            std::process::exit(EXIT_REFUSED);
        }
    }

    /// Reports the console this helper is attached to.
    fn report_console() {
        let (count, _) = console_processes();
        // SAFETY: no arguments; returns the console's window or null.
        let window = unsafe { GetConsoleWindow() };
        // SAFETY: `window` is a window handle or null; both are accepted.
        let visible = !window.is_invalid() && unsafe { IsWindowVisible(window) }.as_bool();
        report(format!(
            "console count={count} window={} visible={}",
            u8::from(!window.is_invalid()),
            u8::from(visible)
        ));
    }

    /// Generates a control event for this process on its own console, behind the interlock.
    fn generate(ctrl_type: u32) {
        require_private_console();
        // SAFETY: group 0 addresses the processes attached to the console of the caller, and
        // `require_private_console` has just established that this process is the only one.
        if let Err(error) = unsafe { GenerateConsoleCtrlEvent(ctrl_type, 0) } {
            fail(format!("GenerateConsoleCtrlEvent({ctrl_type}): {error}"));
        }
    }

    /// Sets or clears this process's "ignore Ctrl-C" attribute.
    fn ignore_ctrl_c(ignore: bool) {
        // SAFETY: a null routine changes only the attribute of the calling process.
        if let Err(error) = unsafe { SetConsoleCtrlHandler(None, ignore) } {
            fail(format!("SetConsoleCtrlHandler(NULL, {ignore}): {error}"));
        }
    }

    pub fn run(role: &str) {
        match role {
            "alone" => alone(),
            "events" => events(),
            "default" => default_action(),
            "panic" => panicking_callback(),
            "noconsole" => no_console(),
            "pty-exit" => pty_exit(),
            "pty-block" => pty_block(super::BLOCK_TIME),
            "pty-hang" => pty_block(Duration::from_secs(60)),
            "pty-default" => pty_default(),
            other => fail(format!("unknown role {other}")),
        }
    }

    /// Generates nothing: shows what console a helper gets, and waits to be looked at.
    fn alone() {
        report_console();
        require_private_console();
        report("private");
        let _ = std::io::stdin().read_line(&mut String::new());
        std::process::exit(EXIT_OK);
    }

    /// Ctrl-Break, Ctrl-C with and without the "ignore" attribute, a burst, and reinstalling.
    fn events() {
        report_console();
        require_private_console();
        let (sender, events) = mpsc::channel();
        let handler = install_reporting("event", &sender);
        report(second_install());

        generate(CTRL_BREAK_EVENT);
        expect_event(&events, ControlEvent::Break);

        // While the attribute is set, Windows reports Ctrl-C to nobody. Ctrl-Break, generated
        // after it, still arrives; nothing arrives before it.
        ignore_ctrl_c(true);
        generate(CTRL_C_EVENT);
        generate(CTRL_BREAK_EVENT);
        expect_event(&events, ControlEvent::Break);
        std::thread::sleep(Duration::from_millis(300));
        if let Ok(event) = events.try_recv() {
            fail(format!("{event:?} arrived although Ctrl-C is ignored"));
        }
        report("ignored");

        ignore_ctrl_c(false);
        generate(CTRL_C_EVENT);
        expect_event(&events, ControlEvent::Interrupt);

        // A burst of both kinds, generated without waiting.
        let burst = [CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_BREAK_EVENT, CTRL_C_EVENT];
        for ctrl_type in burst {
            generate(ctrl_type);
        }
        let mut seen = Vec::new();
        while seen.len() < burst.len() {
            match events.recv_timeout(Duration::from_secs(3)) {
                Ok(event) => seen.push(event),
                Err(_) => break,
            }
        }
        report(format!("burst {seen:?}"));

        // Without a handler, the routine stays out of the way; with a new one, events flow.
        drop(handler);
        let handler = install_reporting("again", &sender);
        generate(CTRL_BREAK_EVENT);
        expect_event(&events, ControlEvent::Break);
        drop(handler);

        report("done");
        std::process::exit(EXIT_OK);
    }

    /// After the handler is dropped, Ctrl-Break does what it does without this module.
    fn default_action() {
        require_private_console();
        let (sender, events) = mpsc::channel();
        let handler = install_reporting("event", &sender);
        // First show that the handler is what keeps this process alive.
        generate(CTRL_BREAK_EVENT);
        expect_event(&events, ControlEvent::Break);
        drop(handler);
        report("dropped");
        generate(CTRL_BREAK_EVENT);
        std::thread::sleep(Duration::from_secs(20));
        report("fail survived Ctrl-Break without a handler");
        std::process::exit(EXIT_FAILED);
    }

    /// A callback that panics neither ends the process nor stops later deliveries.
    fn panicking_callback() {
        require_private_console();
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let (sender, events) = mpsc::channel();
        let handler = ControlHandler::install(move |event| {
            if CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
                report("panicking");
                panic!("deliberate panic in the control callback (expected in this test)");
            }
            let _ = sender.send(event);
        })
        .unwrap_or_else(|error| fail(format!("install: {error}")));
        generate(CTRL_BREAK_EVENT);
        generate(CTRL_BREAK_EVENT);
        expect_event(&events, ControlEvent::Break);
        report(format!("calls {}", CALLS.load(Ordering::SeqCst)));
        drop(handler);
        std::process::exit(EXIT_OK);
    }

    /// A process without a console: installing works and nothing ever arrives.
    fn no_console() {
        let (count, _) = console_processes();
        report(format!("console count={count}"));
        if count != 0 {
            std::process::exit(EXIT_REFUSED);
        }
        // Nothing is generated in this role: there is no console to generate it on.
        let first = ControlHandler::install(|event| report(format!("fail got {event:?}")))
            .unwrap_or_else(|error| fail(format!("install without a console: {error}")));
        report(second_install());
        drop(first);
        let again = ControlHandler::install(|event| report(format!("fail got {event:?}")))
            .unwrap_or_else(|error| fail(format!("install after drop: {error}")));
        drop(again);
        report("done");
        std::process::exit(EXIT_OK);
    }

    /// The pattern a foreground daemon uses: the callback forwards the event and, for the
    /// events that end the process, keeps the OS waiting while the main thread shuts down.
    fn pty_exit() {
        report_console();
        require_private_console();
        ignore_ctrl_c(false);
        let (sender, events) = mpsc::channel();
        let _handler = ControlHandler::install(move |event| {
            report(format!("event {event:?}"));
            let _ = sender.send(event);
            if matches!(event, ControlEvent::Close | ControlEvent::Terminate) {
                std::thread::sleep(CLOSE_GRACE);
                report("fail still running after the grace period");
            }
        })
        .unwrap_or_else(|error| fail(format!("install: {error}")));
        report("ready");
        expect_event(&events, ControlEvent::Interrupt);
        expect_event(&events, ControlEvent::Close);
        // The "shutdown": takes a moment, then the process exits with a code of its choice.
        std::thread::sleep(Duration::from_millis(300));
        report("flushed");
        std::process::exit(EXIT_OK);
    }

    /// The callback blocks for `time` on `Close`; the main thread does nothing.
    fn pty_block(time: Duration) {
        require_private_console();
        let _handler = ControlHandler::install(move |event| {
            report(format!("enter {event:?}"));
            // By this process's own monotonic clock, whatever the timer behind the sleep
            // does: the callback does not return before `time` has passed.
            let start = std::time::Instant::now();
            while start.elapsed() < time {
                std::thread::sleep(time - start.elapsed().min(time));
            }
            report(format!("leave {event:?}"));
        })
        .unwrap_or_else(|error| fail(format!("install: {error}")));
        report("ready");
        std::thread::sleep(LONG + LONG);
        std::process::exit(EXIT_FAILED);
    }

    /// No handler any more when the console closes.
    fn pty_default() {
        require_private_console();
        drop(
            ControlHandler::install(|event| report(format!("fail got {event:?}")))
                .unwrap_or_else(|error| fail(format!("install: {error}"))),
        );
        report("ready");
        std::thread::sleep(LONG + LONG);
        std::process::exit(EXIT_FAILED);
    }
}

#[cfg(windows)]
mod desktop {
    //! What is on the screen, by enumeration: window handles, visibility, and owners. Nothing
    //! is captured, activated, or sent.

    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows::Win32::Foundation::{HANDLE, HWND, LPARAM};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        GetProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetForegroundWindow, GetWindowThreadProcessId, IsWindowVisible,
    };
    use windows::core::BOOL;

    use super::proc;

    /// The process that owns a window.
    fn owner(window: HWND) -> u32 {
        let mut pid = 0u32;
        // SAFETY: `window` is a handle that the system just gave us; `pid` is a valid
        // out-pointer. A window that is gone by now yields 0.
        unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        pid
    }

    unsafe extern "system" fn collect_visible(window: HWND, list: LPARAM) -> BOOL {
        // SAFETY: `list` is the pointer to the `Vec` that `visible_window_owners` passes, which
        // is alive and not otherwise used for the duration of `EnumWindows`.
        let owners = unsafe { &mut *(list.0 as *mut Vec<u32>) };
        // SAFETY: `window` is a valid top-level window handle during the enumeration.
        if unsafe { IsWindowVisible(window) }.as_bool() {
            owners.push(owner(window));
        }
        BOOL::from(true)
    }

    /// The owning process of every visible top-level window.
    pub fn visible_window_owners() -> Vec<u32> {
        let mut owners: Vec<u32> = Vec::new();
        // SAFETY: the callback has the required signature and only uses the pointer, which
        // is valid for the whole call, as a `Vec<u32>`.
        unsafe { EnumWindows(Some(collect_visible), LPARAM(&raw mut owners as isize)) }
            .expect("EnumWindows");
        owners
    }

    /// The process that owns the foreground window, if there is one.
    pub fn foreground_owner() -> Option<u32> {
        // SAFETY: no arguments; returns the foreground window or null.
        let window = unsafe { GetForegroundWindow() };
        (!window.is_invalid()).then(|| owner(window))
    }

    /// `(process, parent, executable name)` for every process, as the process table says.
    /// IDs in it are only hints: see [`console_hosts`].
    fn processes() -> Vec<(u32, u32, String)> {
        // SAFETY: a snapshot of the process list needs no pointers.
        let snapshot =
            unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.expect("process snapshot");
        // SAFETY: on success the handle is open and owned by this function.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot.0) };
        let mut entry =
            PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut list = Vec::new();
        // SAFETY: `snapshot` is an open snapshot handle; `entry` is writable and has its size
        // field set.
        let mut more = unsafe { Process32FirstW(HANDLE(snapshot.as_raw_handle()), &mut entry) };
        while more.is_ok() {
            let length = entry.szExeFile.iter().position(|&unit| unit == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(&entry.szExeFile[..length]);
            list.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
            // SAFETY: as above.
            more = unsafe { Process32NextW(HANDLE(snapshot.as_raw_handle()), &mut entry) };
        }
        list
    }

    /// A console host process of this test, pinned by an open handle.
    #[derive(Debug)]
    pub struct Host {
        pub pid: u32,
        /// The process it serves or that created its pseudoconsole: one of the `parents`
        /// given to [`console_hosts`].
        pub parent: u32,
        _pin: OwnedHandle,
    }

    fn is_console_host(name: &str) -> bool {
        name.eq_ignore_ascii_case("conhost.exe") || name.eq_ignore_ascii_case("OpenConsole.exe")
    }

    /// The console hosts that are direct children of `parents`.
    ///
    /// Process IDs are reused, and the parent ID in the process table is never updated, so
    /// the table alone proves nothing (COMMON.md, "Never act on a process you did not
    /// start"). A host is reported only when all of this holds:
    ///
    /// * its parent is one of `parents`, each given as `(ID, handle)`. **The caller keeps
    ///   those handles open during the call**, so the IDs cannot have been given to other
    ///   processes while the table is read;
    /// * it could be opened, which pins its own ID, and with the handle held the table still
    ///   names the same parent and program for that ID;
    /// * it is not older than its parent: a process created before the parent has the
    ///   parent's ID in the table only because that ID belonged to something else once.
    ///
    /// Only direct children are looked at; no chain of parent links is followed. Nothing is
    /// done to any process: the handles have query access only.
    pub fn console_hosts(parents: &[(u32, HANDLE)]) -> Vec<Host> {
        let candidate = |(pid, parent, name): &(u32, u32, String)| {
            let created = parents.iter().find(|(id, _)| id == parent)?.1;
            is_console_host(name).then_some((*pid, *parent, created))
        };
        let mut hosts = Vec::new();
        for (pid, parent, parent_handle) in processes().iter().filter_map(candidate) {
            // SAFETY: no pointers are passed; failure is handled.
            let opened = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) };
            let Ok(handle) = opened else { continue };
            // SAFETY: on success the handle is open and owned by this function.
            let pin = unsafe { OwnedHandle::from_raw_handle(handle.0) };
            let raw = HANDLE(pin.as_raw_handle());
            // `OpenProcess` ignores the two low bits of the ID.
            // SAFETY: `raw` is an open process handle with query access.
            if unsafe { GetProcessId(raw) } != pid {
                continue;
            }
            let (Some(born), Some(parent_born)) =
                (proc::win::creation_time(raw), proc::win::creation_time(parent_handle))
            else {
                continue;
            };
            if born < parent_born {
                continue;
            }
            hosts.push(Host { pid, parent, _pin: pin });
        }
        // With every candidate pinned, the table is read again: an ID that was reused
        // between the first reading and the pinning shows a different entry now.
        let table = processes();
        hosts.retain(|host| {
            table.iter().any(|(pid, parent, name)| {
                *pid == host.pid && *parent == host.parent && is_console_host(name)
            })
        });
        hosts
    }
}

#[cfg(windows)]
mod pty {
    //! A helper process on a pseudoconsole that the test owns: a console without any window,
    //! whose input and whose end the test controls.

    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString, c_void};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::thread::JoinHandle;
    use std::time::Duration;

    use console_platform::process::ProcessHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON};
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    };
    use windows::core::{PCWSTR, PWSTR};

    use super::{REPORT_ENV, proc};

    fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// An anonymous pipe: `(read end, write end)`, neither inheritable.
    fn pipe() -> (OwnedHandle, OwnedHandle) {
        let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
        // SAFETY: both out-pointers are valid; default security and buffer size.
        unsafe { CreatePipe(&mut read, &mut write, None, 0) }.expect("CreatePipe");
        // SAFETY: on success both handles are open and owned by this function.
        unsafe { (OwnedHandle::from_raw_handle(read.0), OwnedHandle::from_raw_handle(write.0)) }
    }

    /// This process's environment plus `extra`, as a Unicode environment block.
    fn environment_block(extra: &[(&str, &OsStr)]) -> Vec<u16> {
        let mut variables: BTreeMap<String, (OsString, OsString)> = BTreeMap::new();
        let extra = extra.iter().map(|(name, value)| (OsString::from(name), (*value).to_owned()));
        for (name, value) in std::env::vars_os().chain(extra) {
            variables.insert(name.to_string_lossy().to_uppercase(), (name, value));
        }
        let mut block = Vec::new();
        for (name, value) in variables.values() {
            block.extend(name.encode_wide());
            block.push(u16::from(b'='));
            block.extend(value.encode_wide());
            block.push(0);
        }
        block.push(0);
        block
    }

    /// A helper on its own pseudoconsole. Dropping it kills the helper and closes the console.
    pub struct PtyChild {
        console: Option<HPCON>,
        input: File,
        process: ProcessHandle,
        /// The handle `CreateProcessW` returned: the helper itself, whatever happens to its
        /// process ID.
        owner: OwnedHandle,
        drain: Option<JoinHandle<()>>,
        closer: Option<JoinHandle<()>>,
    }

    impl PtyChild {
        /// Starts this test binary as the helper `role`, attached to a new pseudoconsole.
        pub fn spawn(role: &str, report: &Path) -> Self {
            let (input_read, input_write) = pipe();
            let (output_read, output_write) = pipe();
            // SAFETY: both handles are open pipe ends; the console host duplicates them, so
            // they can be closed afterwards.
            let console = unsafe {
                CreatePseudoConsole(
                    COORD { X: 80, Y: 25 },
                    HANDLE(input_read.as_raw_handle()),
                    HANDLE(output_write.as_raw_handle()),
                    0,
                )
            }
            .expect("CreatePseudoConsole");
            drop((input_read, output_write));

            // The console host blocks when nobody reads its output: read it all, always.
            let mut output = File::from(output_read);
            let drain = std::thread::spawn(move || {
                let mut buffer = [0u8; 4096];
                while matches!(output.read(&mut buffer), Ok(length) if length > 0) {}
            });

            let mut size = 0usize;
            // SAFETY: a size query without a buffer; it fails with ERROR_INSUFFICIENT_BUFFER
            // by design, so the result is ignored.
            let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut size) };
            assert_ne!(size, 0, "attribute list size");
            // `usize` elements give the opaque list pointer alignment.
            let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
            let list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
            // SAFETY: `storage` is writable for at least `size` bytes.
            unsafe { InitializeProcThreadAttributeList(Some(list), 1, None, &mut size) }
                .expect("InitializeProcThreadAttributeList");
            // SAFETY: the list is initialised with room for one attribute. For
            // PSEUDOCONSOLE the value is the HPCON itself, passed as the pointer.
            unsafe {
                UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    Some(console.0 as *const c_void),
                    size_of::<HPCON>(),
                    None,
                    None,
                )
            }
            .expect("UpdateProcThreadAttribute");

            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            // The flag with three null handles makes the helper take its standard handles
            // from the pseudoconsole instead of the (redirected) ones of the test runner.
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.lpAttributeList = list;

            let exe = std::env::current_exe().expect("current_exe");
            let program = wide(exe.as_os_str());
            let mut command_line = OsString::from("\"");
            command_line.push(&exe);
            command_line.push("\"");
            for arg in proc::helper_args() {
                command_line.push(" ");
                command_line.push(arg);
            }
            let mut command_line = wide(&command_line);
            let environment = environment_block(&[
                (proc::ROLE_ENV, OsStr::new(role)),
                (REPORT_ENV, report.as_os_str()),
            ]);
            let mut info = PROCESS_INFORMATION::default();
            // SAFETY: every string is NUL-terminated UTF-16 and outlives the call; the
            // command line is mutable; the environment block is double-NUL-terminated;
            // `startup` is a STARTUPINFOEXW (EXTENDED_STARTUPINFO_PRESENT) whose attribute
            // list is alive; `info` is a valid out-pointer. No handles are inherited.
            let created = unsafe {
                CreateProcessW(
                    PCWSTR(program.as_ptr()),
                    Some(PWSTR(command_line.as_mut_ptr())),
                    None,
                    None,
                    false,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                    Some(environment.as_ptr().cast()),
                    PCWSTR::null(),
                    &startup.StartupInfo,
                    &mut info,
                )
            };
            // SAFETY: the list was initialised above and is deleted exactly once.
            unsafe { DeleteProcThreadAttributeList(list) };
            if let Err(error) = created {
                // SAFETY: the pseudoconsole is open and has no client; closed exactly once.
                unsafe { ClosePseudoConsole(console) };
                let _ = drain.join();
                panic!("CreateProcessW: {error}");
            }
            // SAFETY: on success both handles are open and owned by this function.
            let (owner, thread) = unsafe {
                (
                    OwnedHandle::from_raw_handle(info.hProcess.0),
                    OwnedHandle::from_raw_handle(info.hThread.0),
                )
            };
            drop(thread);
            let process = ProcessHandle::open(info.dwProcessId)
                .expect("open the helper")
                .expect("the helper is running");
            Self {
                console: Some(console),
                input: File::from(input_write),
                process,
                owner,
                drain: Some(drain),
                closer: None,
            }
        }

        pub fn pid(&self) -> u32 {
            self.process.pid()
        }

        /// The helper's process handle, open for as long as this value lives.
        pub fn handle(&self) -> HANDLE {
            HANDLE(self.owner.as_raw_handle())
        }

        /// Types `bytes` into the pseudoconsole.
        pub fn send(&mut self, bytes: &[u8]) {
            self.input.write_all(bytes).expect("write to the pseudoconsole");
            self.input.flush().expect("flush");
        }

        /// Closes the pseudoconsole, which sends `CTRL_CLOSE_EVENT` to the helper. Runs on a
        /// thread of its own: the in-box `ClosePseudoConsole` returns only when the console
        /// host has exited, which is after the helper is gone.
        pub fn close_console(&mut self) {
            let console = self.console.take().expect("the console is open");
            self.closer = Some(std::thread::spawn(move || {
                // SAFETY: the pseudoconsole is open and is closed exactly once: it was taken
                // out of the `Option`.
                unsafe { ClosePseudoConsole(console) };
            }));
        }

        /// Waits for the helper to exit and returns its exit code.
        pub fn wait(&self, timeout: Duration) -> Option<i32> {
            self.process.wait(timeout).expect("wait for the helper")
        }
    }

    impl Drop for PtyChild {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait(Duration::from_secs(10));
            if let Some(console) = self.console.take() {
                // SAFETY: the pseudoconsole is open and is closed exactly once.
                unsafe { ClosePseudoConsole(console) };
            }
            if let Some(closer) = self.closer.take() {
                let _ = closer.join();
            }
            if let Some(drain) = self.drain.take() {
                let _ = drain.join();
            }
        }
    }
}

#[cfg(windows)]
mod windows_tests {
    use std::io::Write;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use console_platform::control::CLOSE_GRACE;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::GetCurrentProcess;

    use super::proc::{self, ChildGuard};
    use super::pty::PtyChild;
    use super::{
        BLOCK_TIME, EXIT_OK, LONG, REPORT_ENV, Report, assert_parent_untouched, desktop,
        watch_parent,
    };

    /// `CREATE_NO_WINDOW`: a console of its own, without a window.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// `DETACHED_PROCESS`: no console at all.
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    /// `STATUS_CONTROL_C_EXIT`: the exit code of a process that the default handler ended.
    const CONTROL_C_EXIT: i32 = 0xC000_013A_u32.cast_signed();
    /// The resolution of the system timer that Windows measures its grace period with.
    const TIMER_TICK: Duration = Duration::from_millis(16);
    /// "Not ended by the grace period": clearly before `CLOSE_GRACE`, with seconds to spare
    /// for a busy machine.
    const BEFORE_GRACE: Duration = CLOSE_GRACE.saturating_sub(Duration::from_millis(500));

    fn spawn(role: &str, report: &Report, creation_flags: u32) -> ChildGuard {
        let mut command = proc::self_command(role);
        command
            .env(REPORT_ENV, &report.path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .creation_flags(creation_flags);
        ChildGuard(command.spawn().expect("spawn helper"))
    }

    /// Whether a helper's `console` line says: one attached process, no visible window.
    fn is_private_and_invisible(line: &str) -> bool {
        line.starts_with("console count=1 ") && line.ends_with(" visible=0")
    }

    /// Waits for the helper to exit and returns its exit code.
    #[track_caller]
    fn exit_code(child: &mut ChildGuard, report: &Report) -> i32 {
        match child.wait_timeout(LONG) {
            Some(status) => status.code().expect("Windows processes have exit codes"),
            None => panic!("the helper did not exit; it reported {:#?}", report.lines()),
        }
    }

    /// Neither the helper, nor its console host, nor this process owns a visible window or
    /// the foreground window. `helper` is the helper's open process handle; it pins
    /// `helper_pid` for the duration of the call. Returns the console hosts that were found.
    #[track_caller]
    fn assert_nothing_on_screen(helper_pid: u32, helper: HANDLE) -> Vec<desktop::Host> {
        let own_pid = std::process::id();
        // SAFETY: returns the pseudo-handle of this process; no preconditions.
        let own = unsafe { GetCurrentProcess() };
        // A `CREATE_NO_WINDOW` console is hosted by a child of the helper; the host of a
        // pseudoconsole is a child of the process that created it, which is this one.
        let hosts = desktop::console_hosts(&[(helper_pid, helper), (own_pid, own)]);
        // All of these are pinned while the windows are enumerated: the helper by `helper`,
        // the hosts by the handles in `hosts`, this process by being alive.
        let ours = |pid: &u32| {
            *pid == helper_pid || *pid == own_pid || hosts.iter().any(|host| host.pid == *pid)
        };
        let visible: Vec<u32> = desktop::visible_window_owners().into_iter().filter(ours).collect();
        assert!(visible.is_empty(), "visible windows of {visible:?}; console hosts: {hosts:?}");
        let foreground = desktop::foreground_owner().filter(ours);
        assert_eq!(foreground, None, "a process of this test has the focus; hosts: {hosts:?}");
        hosts
    }

    /// The premise of every other test here: a helper's console is its own, has no window on
    /// the screen, and takes no focus. Nothing is generated in this test.
    #[test]
    fn a_helper_console_is_private_and_invisible() {
        watch_parent();
        let report = Report::new();
        let mut child = spawn("alone", &report, CREATE_NO_WINDOW);
        // Windows 10 build 19045 reports no console window at all for `CREATE_NO_WINDOW`
        // (`window=0`). A hidden one would do as well.
        let console = report.wait_for("console");
        assert!(is_private_and_invisible(&console), "{console}");
        report.wait_for("private");

        // The helper and its console host are alive now: look at the desktop.
        let pid = child.0.id();
        let hosts = assert_nothing_on_screen(pid, HANDLE(child.0.as_raw_handle()));
        assert!(
            hosts.iter().any(|host| host.parent == pid),
            "the helper's console host was looked at: {hosts:?}"
        );

        child.0.stdin.take().expect("stdin").write_all(b"\n").expect("release the helper");
        assert_eq!(exit_code(&mut child, &report), EXIT_OK);
        report.assert_clean();
        assert_parent_untouched();
    }

    /// Brief item 1 (Ctrl-Break and Ctrl-C are delivered), the "ignore Ctrl-C" attribute, a
    /// burst, a second install, and install after drop.
    #[test]
    fn break_and_interrupt_reach_the_handler_of_the_helper_only() {
        watch_parent();
        let report = Report::new();
        let mut child = spawn("events", &report, CREATE_NO_WINDOW);
        let code = exit_code(&mut child, &report);
        let lines = report.lines();
        assert_eq!(code, EXIT_OK, "{lines:#?}");
        report.assert_clean();

        let burst = lines.iter().find(|line| line.starts_with("burst")).expect("burst line");
        assert!(is_private_and_invisible(&lines[0]), "{lines:#?}");
        let expected = [
            "second AlreadyExists",
            "event Break", // Ctrl-Break
            "event Break", // Ctrl-C ignored, then Ctrl-Break
            "ignored",
            "event Interrupt", // Ctrl-C, no longer ignored
        ];
        assert_eq!(&lines[1..=expected.len()], expected, "{lines:#?}");
        // Both kinds of the burst arrive; Windows may merge events of the same kind that are
        // pending together, never events of different kinds.
        assert!(burst.contains("Break") && burst.contains("Interrupt"), "{burst}");
        eprintln!("burst of [Break, Interrupt, Break, Interrupt] was delivered as: {burst}");
        // After drop and reinstall the new callback, and only it, gets the event.
        assert_eq!(&lines[lines.len() - 2..], ["again Break", "done"], "{lines:#?}");
        assert_parent_untouched();
    }

    /// Brief item 4: after the handler is dropped, Ctrl-Break ends the process the way it
    /// does without this module.
    #[test]
    fn after_drop_break_takes_its_default_action() {
        watch_parent();
        let report = Report::new();
        let mut child = spawn("default", &report, CREATE_NO_WINDOW);
        let code = exit_code(&mut child, &report);
        let lines = report.lines();
        assert_eq!(lines, ["event Break", "dropped"], "exit code {code:#x}");
        assert_eq!(code, CONTROL_C_EXIT, "{code:#x}");
        assert_parent_untouched();
    }

    /// Brief item 5, second half: a panicking callback does not end the process.
    #[test]
    fn a_panicking_callback_does_not_end_the_process() {
        watch_parent();
        let report = Report::new();
        let mut child = spawn("panic", &report, CREATE_NO_WINDOW);
        let code = exit_code(&mut child, &report);
        let lines = report.lines();
        assert_eq!(code, EXIT_OK, "{lines:#?}");
        assert_eq!(lines, ["panicking", "calls 2"]);
        assert_parent_untouched();
    }

    /// Brief item 3: without a console, installing works (twice) and nothing arrives.
    #[test]
    fn a_process_without_a_console_can_install() {
        watch_parent();
        let report = Report::new();
        let mut child = spawn("noconsole", &report, DETACHED_PROCESS);
        let code = exit_code(&mut child, &report);
        let lines = report.lines();
        assert_eq!(code, EXIT_OK, "{lines:#?}");
        assert_eq!(lines, ["console count=0", "second AlreadyExists", "done"]);
        assert_parent_untouched();
    }

    /// Brief item 2: `Close`, by closing a pseudoconsole. Also Ctrl-C the way a terminal
    /// sends it (the byte 0x03), and the shutdown pattern of a foreground daemon: the
    /// callback holds the OS off while the main thread finishes and picks the exit code.
    #[test]
    fn close_is_delivered_and_the_process_can_finish_its_shutdown() {
        watch_parent();
        let report = Report::new();
        let mut child = PtyChild::spawn("pty-exit", &report.path);
        report.wait_for("ready");
        let console = report.wait_for("console");
        assert!(is_private_and_invisible(&console), "{console}");
        let hosts = assert_nothing_on_screen(child.pid(), child.handle());
        assert!(
            hosts.iter().any(|host| host.parent == std::process::id()),
            "the host of the pseudoconsole was looked at: {hosts:?}"
        );

        child.send(&[0x03]);
        report.wait_for("event Interrupt");

        child.close_console();
        let code = child.wait(LONG);
        let lines = report.lines();
        // The helper's own exit code, and no `fail` line from a callback that outlived the
        // grace period: the process ended by itself, not by the hand of Windows. No clock is
        // needed to tell the two apart.
        assert_eq!(code, Some(EXIT_OK), "{lines:#?}");
        assert!(report.has("event Close") && report.has("flushed"), "{lines:#?}");
        report.assert_clean();
        assert_parent_untouched();
    }

    /// Brief item 5, first half: the process lives exactly as long as the callback blocks.
    #[test]
    fn a_blocking_callback_delays_the_end_of_the_process() {
        watch_parent();
        let report = Report::new();
        let mut child = PtyChild::spawn("pty-block", &report.path);
        report.wait_for("ready");

        let start = Instant::now();
        child.close_console();
        let code = child.wait(LONG);
        let elapsed = start.elapsed();
        let lines = report.lines();
        // The callback blocked for `BLOCK_TIME` by its own clock and returned (`leave`); only
        // then Windows ended the process.
        assert_eq!(lines, ["ready", "enter Close", "leave Close"], "exit code {code:?}");
        assert_eq!(code, Some(CONTROL_C_EXIT), "{code:x?}");
        // Strict: this clock started before the callback's and stopped after it.
        assert!(elapsed >= BLOCK_TIME, "ended before the callback returned: {elapsed:?}");
        // Generous: anything that is clearly not the grace period running out.
        assert!(elapsed < BEFORE_GRACE, "ended by the grace period, not the return: {elapsed:?}");
        eprintln!("callback blocked {BLOCK_TIME:?}; the process ended {elapsed:?} after the close");
        assert_parent_untouched();
    }

    /// `CLOSE_GRACE` is what Windows grants: a callback that does not return is cut off.
    #[test]
    fn the_os_ends_the_process_after_the_grace_period() {
        watch_parent();
        let report = Report::new();
        let mut child = PtyChild::spawn("pty-hang", &report.path);
        report.wait_for("ready");

        let start = Instant::now();
        child.close_console();
        let code = child.wait(LONG);
        let elapsed = start.elapsed();
        let lines = report.lines();
        // The callback blocks for a minute and never reports `leave`; the main thread sleeps
        // as long. That the helper has ended at all within `LONG` is the cut-off.
        assert_eq!(lines, ["ready", "enter Close"], "exit code {code:?}");
        assert_eq!(code, Some(CONTROL_C_EXIT), "{code:x?}");
        // Strict, to the resolution of the timer Windows uses: not before `CLOSE_GRACE`.
        assert!(elapsed >= CLOSE_GRACE - TIMER_TICK, "cut off early: {elapsed:?}");
        eprintln!("CLOSE_GRACE is {CLOSE_GRACE:?}; Windows ended the process after {elapsed:?}");
        assert_parent_untouched();
    }

    /// After drop, `Close` takes its default action as well: the process ends at once.
    #[test]
    fn after_drop_close_takes_its_default_action() {
        watch_parent();
        let report = Report::new();
        let mut child = PtyChild::spawn("pty-default", &report.path);
        report.wait_for("ready");

        let start = Instant::now();
        child.close_console();
        let code = child.wait(LONG);
        let elapsed = start.elapsed();
        assert_eq!(report.lines(), ["ready"]);
        assert_eq!(code, Some(CONTROL_C_EXIT), "{code:x?}");
        // Generous: anything that is clearly not a routine that blocked until the grace
        // period ran out.
        assert!(elapsed < BEFORE_GRACE, "took {elapsed:?}");
        assert_parent_untouched();
    }
}

// ---------------------------------------------------------------------------------------
// Linux and macOS (compile-checked on the Windows development machine; pending CI)
// ---------------------------------------------------------------------------------------

#[cfg(unix)]
mod unix_helper {
    //! The roles a helper process plays on Linux and macOS.

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use console_platform::control::{ControlEvent, ControlHandler};

    use super::{
        EXIT_FAILED, EXIT_OK, LONG, expect_event, fail, install_reporting, report, second_install,
    };

    /// A test runner may ignore some signals (`nohup`), and ignored signals are inherited and
    /// respected by the handler. The helper starts from the default actions.
    fn default_signal_actions() {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: restores the default action of a signal in this process, before any
            // handler is installed and before any other thread exists.
            unsafe { libc::signal(signal, libc::SIG_DFL) };
        }
    }

    pub fn run(role: &str) {
        default_signal_actions();
        match role {
            "events" => events(),
            "default" => default_action(),
            "panic" => panicking_callback(),
            "block" => blocking_callback(),
            other => fail(format!("unknown role {other}")),
        }
    }

    /// The three signals, one after the other, as the test sends them.
    fn events() {
        let (sender, events) = mpsc::channel();
        let handler = install_reporting("event", &sender);
        report(second_install());
        report("ready");
        expect_event(&events, ControlEvent::Interrupt);
        expect_event(&events, ControlEvent::Terminate);
        expect_event(&events, ControlEvent::Close);
        drop(handler);
        let handler = install_reporting("again", &sender);
        report("reinstalled");
        expect_event(&events, ControlEvent::Terminate);
        drop(handler);
        report("done");
        std::process::exit(EXIT_OK);
    }

    /// After the handler is dropped, a signal does what it does without this module.
    fn default_action() {
        let (sender, events) = mpsc::channel();
        let handler = install_reporting("event", &sender);
        report("ready");
        expect_event(&events, ControlEvent::Terminate);
        drop(handler);
        report("dropped");
        std::thread::sleep(LONG);
        report("fail survived SIGTERM without a handler");
        std::process::exit(EXIT_FAILED);
    }

    /// A callback that panics neither ends the process nor stops later deliveries.
    fn panicking_callback() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let (sender, events) = mpsc::channel();
        let _handler = ControlHandler::install(move |event| {
            if CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
                report("panicking");
                panic!("deliberate panic in the control callback (expected in this test)");
            }
            let _ = sender.send(event);
        })
        .unwrap_or_else(|error| fail(format!("install: {error}")));
        report("ready");
        expect_event(&events, ControlEvent::Terminate);
        report(format!("calls {}", CALLS.load(Ordering::SeqCst)));
        std::process::exit(EXIT_OK);
    }

    /// A callback that blocks: the signal's default action does not happen meanwhile (or
    /// ever), and the process ends when the main thread says so.
    fn blocking_callback() {
        let (sender, events) = mpsc::channel();
        let _handler = ControlHandler::install(move |event| {
            report(format!("enter {event:?}"));
            let _ = sender.send(event);
            std::thread::sleep(LONG);
        })
        .unwrap_or_else(|error| fail(format!("install: {error}")));
        report("ready");
        expect_event(&events, ControlEvent::Close);
        std::thread::sleep(Duration::from_millis(500));
        report("flushed");
        std::process::exit(EXIT_OK);
    }
}

#[cfg(unix)]
mod unix_tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;

    use rustix::process::{Pid, Signal, kill_process};

    use super::proc::{self, ChildGuard};
    use super::{EXIT_OK, LONG, REPORT_ENV, Report, assert_parent_untouched, watch_parent};

    fn spawn(role: &str, report: &Report) -> ChildGuard {
        let mut command = proc::self_command(role);
        command.env(REPORT_ENV, &report.path).stdin(Stdio::null()).stdout(Stdio::null());
        ChildGuard(command.spawn().expect("spawn helper"))
    }

    /// Signals the helper, and only the helper: a positive process ID of a child that this
    /// test still owns.
    fn signal(child: &ChildGuard, signal: Signal) {
        let pid = i32::try_from(child.0.id()).ok().and_then(Pid::from_raw).expect("child pid");
        kill_process(pid, signal).expect("signal the helper");
    }

    #[track_caller]
    fn exit_status(child: &mut ChildGuard, report: &Report) -> std::process::ExitStatus {
        match child.wait_timeout(LONG) {
            Some(status) => status,
            None => panic!("the helper did not exit; it reported {:#?}", report.lines()),
        }
    }

    /// Brief item 6: SIGINT, SIGTERM, and SIGHUP map to the three events.
    #[test]
    fn the_three_signals_map_to_the_three_events() {
        watch_parent();
        let report = Report::new();
        let mut child = spawn("events", &report);
        report.wait_for("ready");
        signal(&child, Signal::INT);
        report.wait_for("event Interrupt");
        signal(&child, Signal::TERM);
        report.wait_for("event Terminate");
        signal(&child, Signal::HUP);
        report.wait_for("event Close");
        report.wait_for("reinstalled");
        signal(&child, Signal::TERM);
        let status = exit_status(&mut child, &report);
        let lines = report.lines();
        assert_eq!(status.code(), Some(EXIT_OK), "{lines:#?}");
        assert_eq!(
            lines,
            [
                "second AlreadyExists",
                "ready",
                "event Interrupt",
                "event Terminate",
                "event Close",
                "reinstalled",
                "again Terminate",
                "done",
            ]
        );
        report.assert_clean();
        assert_parent_untouched();
    }

    /// After the handler is dropped, SIGTERM ends the process again.
    #[test]
    fn after_drop_a_signal_takes_its_default_action() {
        watch_parent();
        let report = Report::new();
        let mut child = spawn("default", &report);
        report.wait_for("ready");
        signal(&child, Signal::TERM);
        report.wait_for("dropped");
        signal(&child, Signal::TERM);
        let status = exit_status(&mut child, &report);
        assert_eq!(status.signal(), Some(Signal::TERM.as_raw()), "{status:?}");
        assert_eq!(report.lines(), ["ready", "event Terminate", "dropped"]);
        assert_parent_untouched();
    }

    #[test]
    fn a_panicking_callback_does_not_end_the_process() {
        watch_parent();
        let report = Report::new();
        let mut child = spawn("panic", &report);
        report.wait_for("ready");
        signal(&child, Signal::INT);
        report.wait_for("panicking");
        signal(&child, Signal::TERM);
        let status = exit_status(&mut child, &report);
        let lines = report.lines();
        assert_eq!(status.code(), Some(EXIT_OK), "{lines:#?}");
        assert_eq!(lines, ["ready", "panicking", "calls 2"]);
        assert_parent_untouched();
    }

    #[test]
    fn a_blocking_callback_keeps_the_process_alive_until_it_exits_itself() {
        watch_parent();
        let report = Report::new();
        let mut child = spawn("block", &report);
        report.wait_for("ready");
        signal(&child, Signal::HUP);
        let status = exit_status(&mut child, &report);
        let lines = report.lines();
        assert_eq!(status.code(), Some(EXIT_OK), "{lines:#?}");
        assert_eq!(lines, ["ready", "enter Close", "flushed"]);
        assert_parent_untouched();
    }
}
