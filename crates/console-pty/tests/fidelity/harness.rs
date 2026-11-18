//! Shared machinery: the two ConPTY builds, the fixture and its scripts, capturing output with
//! arrival times, and recording measurements.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use console_pty::conpty::{
    ConptyApi, ConptyBuild, ConptySession, InputWriter, OutputReader, SpawnConfig,
};

/// Bound for anything that should take milliseconds. No wait in this suite is unbounded.
pub const TIMEOUT: Duration = Duration::from_secs(20);

/// The two ConPTY builds every case runs against (spec §5.8 MUST 1 and 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    /// The pinned side-by-side pair (`console_pty::pin`, ADR-111).
    Pinned,
    /// The ConPTY of the Windows build the test runs on.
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

/// Declares `<name>::pinned` and `<name>::inbox` tests that run `$body(which, &api)`. Without
/// the pinned build installed the pinned variant prints a visible skip reason, or fails when
/// `CONSOLE_REQUIRE_PINNED_CONPTY=1` (`tests/shared/pinned.rs`).
macro_rules! both_builds {
    ($name:ident, $body:path) => {
        mod $name {
            use crate::harness::Which;

            #[test]
            fn pinned() {
                if let Some(api) = crate::harness::api(Which::Pinned) {
                    $body(Which::Pinned, &api);
                }
            }

            #[test]
            fn inbox() {
                if let Some(api) = crate::harness::api(Which::Inbox) {
                    $body(Which::Inbox, &api);
                }
            }
        }
    };
}
pub(crate) use both_builds;

/// Loads a build's function table, or returns `None` (after printing why) if the pinned build
/// is not installed.
pub fn api(which: Which) -> Option<ConptyApi> {
    let build = match which {
        Which::Pinned => ConptyBuild::Pinned { dir: crate::pinned::pinned_dir()? },
        Which::Inbox => ConptyBuild::Inbox,
    };
    Some(ConptyApi::load(&build).unwrap_or_else(|e| panic!("cannot load {build:?}: {e}")))
}

/// The Windows builds whose in-box console host the recorded in-box findings were measured on
/// (Windows 10 2004 to 22H2 share one `conhost.exe`, file version 10.0.19041.x).
pub const INBOX_MEASURED_BUILDS: std::ops::RangeInclusive<u32> = 19_041..=19_045;

/// The build number of the running Windows, from `cmd /c ver`.
pub fn os_build() -> Option<u32> {
    static BUILD: OnceLock<Option<u32>> = OnceLock::new();
    *BUILD.get_or_init(|| {
        let cmd = Path::new(&std::env::var_os("SystemRoot")?).join("System32").join("cmd.exe");
        // CREATE_NO_WINDOW: nothing may open a window on a machine that is in use.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let output = std::process::Command::new(cmd)
            .args(["/d", "/c", "ver"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let inside = text.split('[').nth(1)?.split(']').next()?;
        inside.split_whitespace().last()?.split('.').nth(2)?.parse().ok()
    })
}

/// Whether the recorded in-box findings apply to this Windows build. On another build the
/// measurement still runs and is recorded, but not asserted, and the reason is printed.
pub fn inbox_findings_apply(what: &str) -> bool {
    let build = os_build();
    if build.is_some_and(|build| INBOX_MEASURED_BUILDS.contains(&build)) {
        return true;
    }
    eprintln!(
        "SKIP assertion: {what} was recorded for the in-box ConPTY of Windows builds {}..={}; \
         this is build {build:?}. The measurement is recorded, not asserted.",
        INBOX_MEASURED_BUILDS.start(),
        INBOX_MEASURED_BUILDS.end(),
    );
    false
}

/// Path of the fixture built from `src/bin/fidelity_fixture/`.
pub fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fidelity-fixture"))
}

/// A fixture script: one step per line (see the fixture's documentation).
#[derive(Debug, Clone, Default)]
pub struct Script {
    steps: Vec<String>,
}

impl Script {
    pub fn new() -> Script {
        Script::default()
    }

    /// Adds a step as written.
    pub fn step(&mut self, step: impl Into<String>) -> &mut Script {
        self.steps.push(step.into());
        self
    }

    /// One console write of `bytes` (nothing for an empty slice).
    pub fn write(&mut self, bytes: &[u8]) -> &mut Script {
        if !bytes.is_empty() {
            self.steps.push(format!("w:{}", hex(bytes)));
        }
        self
    }

    pub fn sleep(&mut self, ms: u64) -> &mut Script {
        self.steps.push(format!("s:{ms}"));
        self
    }

    /// Writes the script to a file of its own and returns the fixture argument naming it.
    fn to_arg(&self) -> (tempfile::TempPath, String) {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fidelity-scripts");
        std::fs::create_dir_all(&dir).expect("create the script directory");
        let mut file = tempfile::Builder::new()
            .prefix("script-")
            .suffix(".txt")
            .tempfile_in(&dir)
            .expect("create a script file");
        std::io::Write::write_all(&mut file, self.steps.join("\n").as_bytes())
            .expect("write the script");
        let path = file.into_temp_path();
        let arg = format!("@{}", path.display());
        (path, arg)
    }
}

/// A fixture running in a session, with its output being captured. Dropping it ends the
/// session (the job is terminated and the pseudoconsole closed; nothing is left behind).
pub struct Run {
    pub session: ConptySession,
    pub input: InputWriter,
    pub cap: Capture,
    _script: Option<tempfile::TempPath>,
}

impl Run {
    /// A session of some other program, captured like a fixture run.
    pub fn from_parts(session: ConptySession, reader: OutputReader, input: InputWriter) -> Run {
        Run { session, input, cap: Capture::start(reader), _script: None }
    }
}

/// Starts the fixture with `script` in a `cols` x `rows` session.
pub fn spawn(api: &ConptyApi, script: &Script, cols: u16, rows: u16) -> Run {
    let (script, arg) = script.to_arg();
    let mut cfg = SpawnConfig::new(fixture());
    cfg.args = vec![arg.into()];
    (cfg.cols, cfg.rows) = (cols, rows);
    let (session, reader, input) = ConptySession::spawn(api, &cfg).expect("spawn the fixture");
    Run { session, input, cap: Capture::start(reader), _script: Some(script) }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    bytes: Vec<u8>,
    /// For each read: the stream length after it, and when it completed.
    reads: Vec<(usize, Instant)>,
    eof: bool,
}

/// Reads an [`OutputReader`] to the end on a background thread, keeping when each byte
/// arrived, and lets tests wait for bytes with a timeout.
#[derive(Clone)]
pub struct Capture {
    shared: Arc<Shared>,
    pub started: Instant,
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
                let now = Instant::now();
                let mut state = thread_shared.state.lock().unwrap();
                if n == 0 {
                    state.eof = true;
                } else {
                    state.bytes.extend_from_slice(&buf[..n]);
                    let len = state.bytes.len();
                    state.reads.push((len, now));
                }
                thread_shared.changed.notify_all();
                if n == 0 {
                    return;
                }
            }
        });
        Capture { shared, started: Instant::now() }
    }

    /// Everything captured so far.
    pub fn snapshot(&self) -> Vec<u8> {
        self.shared.state.lock().unwrap().bytes.clone()
    }

    pub fn len(&self) -> usize {
        self.shared.state.lock().unwrap().bytes.len()
    }

    /// When the byte at `offset` arrived, if it has.
    pub fn arrival(&self, offset: usize) -> Option<Instant> {
        let state = self.shared.state.lock().unwrap();
        let at = state.reads.partition_point(|(end, _)| *end <= offset);
        state.reads.get(at).map(|(_, when)| *when)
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
            searched = searched.max(state.bytes.len().saturating_sub(needle.len() - 1));
            let now = Instant::now();
            if state.eof || now >= deadline {
                return None;
            }
            state = self.shared.changed.wait_timeout(state, deadline - now).unwrap().0;
        }
    }

    pub fn wait_for(&self, needle: &[u8], timeout: Duration) -> Option<usize> {
        self.wait_for_from(needle, 0, timeout)
    }

    /// Like [`wait_for`](Self::wait_for) with [`TIMEOUT`]; a miss fails the test and shows
    /// what did arrive.
    pub fn expect(&self, needle: &[u8]) -> usize {
        self.wait_for(needle, TIMEOUT).unwrap_or_else(|| {
            panic!(
                "{} did not arrive within {TIMEOUT:?}. Output: {}",
                printable(needle),
                brief(&self.snapshot(), 3000)
            )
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
}

/// Position of the first occurrence of `needle` in `haystack`.
pub fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// Every position of `needle` in `haystack`, not overlapping.
pub fn find_all(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = find(&haystack[from..], needle) {
        found.push(from + at);
        from += at + needle.len().max(1);
    }
    found
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Renders bytes for humans: `\e` for ESC, `\a` for BEL, `\r`, `\n`, `\\`, `\xNN` for other
/// non-printable bytes; UTF-8 text stays text.
pub fn printable(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            match ch {
                '\x1b' => out.push_str("\\e"),
                '\x07' => out.push_str("\\a"),
                '\r' => out.push_str("\\r"),
                '\n' => out.push_str("\\n"),
                '\\' => out.push_str("\\\\"),
                '|' => out.push_str("\\x7c"),
                '`' => out.push_str("\\x60"),
                ' '..='~' => out.push(ch),
                c if (c as u32) < 0x20 || (0x7f..=0x9f).contains(&(c as u32)) => {
                    out.push_str(&format!("\\u{{{:x}}}", c as u32));
                }
                c => out.push(c),
            }
        }
        for byte in chunk.invalid() {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    out
}

/// [`printable`], shortened to about `max` characters with the middle left out.
pub fn brief(bytes: &[u8], max: usize) -> String {
    let text = printable(bytes);
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text;
    }
    let head: String = chars[..max * 2 / 3].iter().collect();
    let tail: String = chars[chars.len() - max / 3..].iter().collect();
    format!("{head}…({} bytes)…{tail}", bytes.len())
}

/// Records a measurement: printed, and written to
/// `<target>/tmp/fidelity/<key>.<build>.md` for the spike report.
pub fn record(which: Which, key: &str, text: &str) {
    eprintln!("RECORD [{}] {key}:\n{text}", which.name());
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fidelity");
    std::fs::create_dir_all(&dir).expect("create the record directory");
    std::fs::write(dir.join(format!("{key}.{}.md", which.name())), text).expect("write the record");
}

pub fn ms(duration: Duration) -> String {
    format!("{:.1} ms", duration.as_secs_f64() * 1000.0)
}

/// A number unique within this test process, for sentinels and nonces.
pub fn unique() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Fails unless this process has no console-host child left (read-only look at the process
/// table; nothing found is ever acted upon, `tests/shared/proctable.rs`).
pub fn assert_no_hosts_left() {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let hosts = crate::proctable::console_host_children();
        if hosts.is_empty() {
            return;
        }
        assert!(Instant::now() < deadline, "console hosts left behind: {hosts:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}
