//! Machine and build facts recorded next to every benchmark result (spec §1.5: "Every result
//! records hardware, OS, display refresh rate, build profile, and dataset").
//!
//! **Platform code.** Spec §11.1 rule 4 keeps `cfg(windows)` / `cfg(unix)` out of product
//! code outside the adapter crates. This package is test tooling, not product code, and its
//! brief (WP M0-08) allows it to ask each OS directly: Windows through one Windows PowerShell
//! (CIM) query, Linux through `/proc` and `/etc/os-release`, macOS through `sysctl` and
//! `sw_vers`. All three collectors compile on every platform's own target; their parsers are
//! plain functions that are unit-tested on every platform.
//!
//! Collection is best effort: a fact that cannot be determined is recorded as `"unknown"`,
//! `0`, or `null`, and never fails or blocks a benchmark run (every external command has a
//! timeout).
//!
//! **No windows.** Every external command is built by `ChildSpec`, which on Windows sets
//! `CREATE_NO_WINDOW`: a benchmark started from a process without a console (an IDE, a
//! scheduled task) must not flash a console window on the desktop of the person using the
//! machine.
//!
//! **The machine's execution policy.** The Windows query starts PowerShell without a policy
//! switch, and `ChildSpec` drops a process-scope policy inherited from whatever started the
//! benchmark: the query runs under the policy configured for the user and the machine
//! (STATUS F-53). What PowerShell refuses or cannot do is printed as `SKIP: <reason>`; the
//! facts concerned stay unknown and the run continues.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Placeholder for a text fact that could not be determined.
pub const UNKNOWN: &str = "unknown";

/// Upper bound for one external query. The Windows CIM query takes 1–4 s cold on a desktop and
/// over 20 s on the first run of a fresh builder (the standard user's first PowerShell start).
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// How long to wait for a finished command's output to be drained.
const READER_GRACE: Duration = Duration::from_secs(2);

/// Hardware, OS, and build facts of the machine a benchmark ran on (spec §1.5).
///
/// Field order is the JSON key order of result and baseline files; append new fields at the
/// end so stored baselines keep producing small diffs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineInfo {
    /// OS product name, e.g. `Microsoft Windows 10 Home`; the bare OS family
    /// (`windows`, `linux`, `macos`) when the product name is unavailable.
    pub os: String,
    /// OS build: Windows `10.0.<build>.<revision>`, Linux kernel release, macOS
    /// `<version> (<build>)`.
    pub os_build: String,
    /// CPU architecture the benchmark was compiled for, e.g. `x86_64`.
    pub arch: String,
    /// CPU model string as the OS reports it.
    pub cpu_model: String,
    /// Logical cores available to the benchmark process; `0` when unknown.
    pub logical_cores: u32,
    /// Physical memory visible to the OS, in bytes; `0` when unknown.
    pub ram_bytes: u64,
    /// `rustc --version` of the compiler that built the benchmark.
    pub rustc: String,
    /// Target triple the benchmark was compiled for.
    pub target: String,
    /// Cargo profile family: `release` (which `cargo bench` uses) or `debug`.
    pub profile: String,
    /// Optimisation level of the benchmark crate (`0`–`3`, `s`, `z`).
    pub opt_level: String,
    /// Whether debug assertions were compiled in.
    pub debug_assertions: bool,
    /// Commit of the source tree at run time (`git rev-parse HEAD`).
    pub git_commit: String,
    /// Whether the working tree had uncommitted changes (modified, staged, or untracked
    /// files) outside `benchmarks/baselines/`; `null` when unknown. Stored baselines are
    /// data that no build reads, so refreshing them does not make the measured code differ
    /// from `git_commit`. A result with `true` or `null` here cannot become a baseline.
    pub git_dirty: Option<bool>,
    /// Whether real-time antivirus scanning was on. Windows: Microsoft Defender real-time
    /// protection (spec §10.1 requires gates to run with it enabled). `null` when unknown
    /// or when the platform has no standard scanner to ask (Linux, macOS).
    pub realtime_av: Option<bool>,
    /// Refresh rate of the primary display in Hz; `null` when unknown (headless, or not
    /// collected on Linux and macOS yet — needed first by the M-02 benchmark).
    pub display_hz: Option<u32>,
    /// Scheduling priority of the benchmark process (Windows priority class, POSIX nice
    /// value). `scripts/cargo-slot` lowers it, which matters when the machine is shared.
    pub process_priority: Option<String>,
    /// CPU load in percent when the facts were collected, just before the measurement
    /// (Windows: `Win32_Processor.LoadPercentage`; Linux: 1-minute load average divided by
    /// the logical core count). `null` when unknown.
    pub cpu_load_percent: Option<u32>,
    /// `codegen-units` the workspace crates were compiled with: the per-checkout value set
    /// by `scripts/cargo-slot.ps1`, or `profile default` when cargo ran without the wrapper.
    /// Third-party crates are pinned to 16 in the root manifest. It can change optimised
    /// code slightly, so two results built with different values are not strictly
    /// like for like.
    pub codegen_units: String,
}

/// Facts that only the OS can provide. Everything defaults to "not determined".
#[derive(Debug, Default, PartialEq, Eq)]
struct OsFacts {
    os: Option<String>,
    os_build: Option<String>,
    cpu_model: Option<String>,
    ram_bytes: Option<u64>,
    realtime_av: Option<bool>,
    display_hz: Option<u32>,
    process_priority: Option<String>,
    cpu_load_percent: Option<u32>,
}

impl MachineInfo {
    /// Collects the facts for this machine and build. Best effort: this never fails and
    /// never blocks longer than the command timeouts; unknown facts are recorded as
    /// [`UNKNOWN`], `0`, or `None`.
    #[must_use]
    pub fn collect() -> MachineInfo {
        let logical_cores = std::thread::available_parallelism()
            .map(|n| u32::try_from(n.get()).unwrap_or(u32::MAX))
            .unwrap_or(0);
        let facts = os_facts(logical_cores);
        let (git_commit, git_dirty) = git_state(Path::new(env!("CARGO_MANIFEST_DIR")));
        MachineInfo {
            os: facts.os.unwrap_or_else(|| std::env::consts::OS.to_owned()),
            os_build: facts.os_build.unwrap_or_else(|| UNKNOWN.to_owned()),
            arch: std::env::consts::ARCH.to_owned(),
            cpu_model: facts.cpu_model.unwrap_or_else(|| UNKNOWN.to_owned()),
            logical_cores,
            ram_bytes: facts.ram_bytes.unwrap_or(0),
            rustc: env!("CONSOLE_BENCH_RUSTC").to_owned(),
            target: env!("CONSOLE_BENCH_TARGET").to_owned(),
            profile: env!("CONSOLE_BENCH_PROFILE").to_owned(),
            opt_level: env!("CONSOLE_BENCH_OPT_LEVEL").to_owned(),
            debug_assertions: cfg!(debug_assertions),
            git_commit: git_commit.unwrap_or_else(|| UNKNOWN.to_owned()),
            git_dirty,
            realtime_av: facts.realtime_av,
            display_hz: facts.display_hz,
            process_priority: facts.process_priority,
            cpu_load_percent: facts.cpu_load_percent,
            codegen_units: env!("CONSOLE_BENCH_CODEGEN_UNITS").to_owned(),
        }
    }
}

/// Win32 `CREATE_NO_WINDOW`: a console child process gets no console window.
#[cfg(any(windows, test))]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Where a PowerShell that was started with a policy switch keeps that policy for its
/// children: the process scope, which wins over the policy configured for the user and the
/// machine. No child of this module inherits it (see the module documentation).
const PROCESS_SCOPE_POLICY: &str = "PSExecutionPolicyPreference";

/// At most this many refusals of one query are printed.
#[cfg(any(windows, test))]
const MAX_REPORTED_ERRORS: usize = 5;

/// One external query, described before it becomes a process. The only place in this module
/// that builds a [`Command`], so that no child can be started without the window rule.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChildSpec {
    program: String,
    args: Vec<String>,
    /// Win32 process creation flags. Always contains `CREATE_NO_WINDOW` on Windows; `0` and
    /// unused elsewhere.
    creation_flags: u32,
}

impl ChildSpec {
    fn new(program: &str, args: &[&str]) -> ChildSpec {
        #[cfg(windows)]
        let creation_flags = CREATE_NO_WINDOW;
        #[cfg(not(windows))]
        let creation_flags = 0;
        ChildSpec {
            program: program.to_owned(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            creation_flags,
        }
    }

    /// The command for this query: no stdin, stdout captured, stderr discarded, no inherited
    /// process-scope execution policy, and on Windows the creation flags of the spec.
    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        command.env_remove(PROCESS_SCOPE_POLICY);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(self.creation_flags);
        }
        command
    }
}

/// Whether a text fact is missing: empty, or the [`UNKNOWN`] placeholder.
fn is_unknown(fact: &str) -> bool {
    let fact = fact.trim();
    fact.is_empty() || fact == UNKNOWN
}

impl MachineInfo {
    /// The first of the facts that identify a machine — `cpu_model`, `logical_cores`, `os`,
    /// `os_build` — that could not be determined, or `None` when all four are known.
    ///
    /// A result with an unknown identity can be neither compared nor stored as a baseline:
    /// two placeholders are equal as strings, but say nothing about the machines behind
    /// them (spec §1.5: baselines are per platform, on fixed reference hardware).
    #[must_use]
    pub fn unknown_identity_fact(&self) -> Option<&'static str> {
        if is_unknown(&self.cpu_model) {
            Some("cpu_model")
        } else if self.logical_cores == 0 {
            Some("logical_cores")
        } else if is_unknown(&self.os) {
            Some("os")
        } else if is_unknown(&self.os_build) {
            Some("os_build")
        } else {
            None
        }
    }

    /// `os_build` split into the build that identifies the OS release and the update
    /// revision, when the string has one.
    ///
    /// Windows reports `10.0.<build>.<revision>`: the revision changes with every monthly
    /// update, the build only with a feature release, so `10.0.19045.6466` is
    /// `("10.0.19045", Some("6466"))`. Every other form (a Linux kernel release, a macOS
    /// version with its build) is one build without a revision. The gate compares the build
    /// strictly and reports a different revision as a note.
    #[must_use]
    pub fn os_build_parts(&self) -> (&str, Option<&str>) {
        let build = self.os_build.trim();
        let numeric = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        match build.rsplit_once('.') {
            Some((release, revision))
                if release.split('.').count() == 3
                    && release.split('.').all(numeric)
                    && numeric(revision) =>
            {
                (release, Some(revision))
            }
            _ => (build, None),
        }
    }
}

/// Runs `program` with `args` and returns its stdout when it exits successfully within
/// [`COMMAND_TIMEOUT`]. The child is killed on timeout, so a hanging tool cannot hang a
/// benchmark run. On Windows the child has no console window (see `ChildSpec`).
fn run_command(program: &str, args: &[&str]) -> Option<String> {
    try_command(program, args).ok()
}

/// [`run_command`], with the reason when there is no output: the program could not be started
/// (it is missing, or the machine refused it), did not finish in time, or reported a failure.
fn try_command(program: &str, args: &[&str]) -> Result<String, String> {
    let spawned = ChildSpec::new(program, args).command().spawn();
    let mut child = spawned.map_err(|error| format!("{program} could not be started: {error}"))?;
    let Some(mut stdout) = child.stdout.take() else {
        // `ChildSpec::command` always pipes stdout; stop the child rather than leave it.
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("{program} has no output pipe"));
    };
    // Read on a helper thread so a child that fills the pipe cannot deadlock the wait below.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });

    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{program} did not finish within {} s and was stopped",
                    COMMAND_TIMEOUT.as_secs()
                ));
            }
        }
    };
    if !status.success() {
        return Err(format!("{program} ended with {status}"));
    }
    // The child has exited, so its end of the pipe is closed and the reader finishes at
    // once. The bound only guards against a grandchild that inherited the pipe and lives on.
    let bytes = rx
        .recv_timeout(READER_GRACE)
        .map_err(|_| format!("the output of {program} could not be read"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// `(HEAD commit, working tree dirty)` of the repository containing `dir`, the directory of
/// this package. Changes below `<dir>/baselines/` do not count as dirty (see
/// [`MachineInfo::git_dirty`]).
fn git_state(dir: &Path) -> (Option<String>, Option<bool>) {
    let dir = dir.to_string_lossy();
    let commit = run_command("git", &["-C", &dir, "rev-parse", "HEAD"])
        .map(|out| out.trim().to_owned())
        .filter(|s| !s.is_empty());
    // `:/` is the whole repository; the `baselines` exclusion is relative to `dir`. The build
    // farm's job adds the junit sections to `.config/nextest.toml` of its fresh clone before
    // it runs anything; that edit is the farm's, not a change of the measured source.
    let dirty = run_command(
        "git",
        &[
            "-C",
            &dir,
            "status",
            "--porcelain",
            "--",
            ":/",
            ":(exclude)baselines",
            ":(top,exclude).config/nextest.toml",
        ],
    )
    .map(|out| !out.trim().is_empty());
    (commit, dirty)
}

/// Trimmed, non-empty text, or `None`.
fn non_empty(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

// ---------------------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------------------

/// One Windows PowerShell query for every OS fact, printed as `key=value` lines. Windows
/// PowerShell 5.1 ships with every supported Windows version. Each line is one statement and
/// the script uses single quotes only, so it can be joined with `;` and survives
/// command-line quoting unchanged. `{PID}` is replaced before use.
///
/// The query is an inline command, which every execution policy allows. A policy can still
/// refuse to load a module that a line needs (Defender's cmdlets are a script module); that
/// line then yields nothing, and the last line prints what PowerShell said as `error=` lines.
#[cfg(windows)]
const WINDOWS_QUERY: &str = "\
$ErrorActionPreference = 'SilentlyContinue'
$os = Get-CimInstance Win32_OperatingSystem
$cv = Get-ItemProperty 'HKLM:\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion'
$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
$cs = Get-CimInstance Win32_ComputerSystem
$vc = Get-CimInstance Win32_VideoController | Where-Object { $_.CurrentRefreshRate } | Select-Object -First 1
$mp = Get-MpComputerStatus
$pr = Get-Process -Id {PID}
'os=' + $os.Caption
'os_version=' + $os.Version
'os_revision=' + $cv.UBR
'cpu_model=' + $cpu.Name
'cpu_load_percent=' + $cpu.LoadPercentage
'ram_bytes=' + $cs.TotalPhysicalMemory
'display_hz=' + $vc.CurrentRefreshRate
'realtime_av=' + $mp.RealTimeProtectionEnabled
'process_priority=' + $pr.PriorityClass
foreach ($e in $Error) { 'error=' + ($e.ToString() -replace '\\s+', ' ') }
exit 0
";

#[cfg(windows)]
fn os_facts(_logical_cores: u32) -> OsFacts {
    let script = WINDOWS_QUERY
        .replace("{PID}", &std::process::id().to_string())
        .lines()
        .collect::<Vec<_>>()
        .join("; ");
    // No policy switch: the query runs under the machine's execution policy (STATUS F-53).
    // What is refused is reported and skipped, never retried another way.
    let args = ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script.as_str()];
    match try_command("powershell.exe", &args) {
        Ok(report) => {
            for error in parse_windows_errors(&report) {
                eprintln!("SKIP: a Windows machine fact was not collected: {error}");
            }
            parse_windows_report(&report)
        }
        Err(reason) => {
            eprintln!("SKIP: the Windows machine facts were not collected: {reason}");
            OsFacts::default()
        }
    }
}

/// What PowerShell could not do while it ran the Windows query: the values of the `error=`
/// lines, each once, at most [`MAX_REPORTED_ERRORS`].
#[cfg(any(windows, test))]
fn parse_windows_errors(report: &str) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    let reported = report
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| key.trim() == "error")
        .filter_map(|(_, message)| non_empty(message));
    for message in reported {
        if errors.len() < MAX_REPORTED_ERRORS && !errors.contains(&message) {
            errors.push(message);
        }
    }
    errors
}

/// Parses the `key=value` lines printed by the Windows query. Missing or empty values stay
/// "not determined".
#[cfg(any(windows, test))]
fn parse_windows_report(report: &str) -> OsFacts {
    let value = |key: &str| {
        report
            .lines()
            .filter_map(|line| line.split_once('='))
            .find(|(k, _)| k.trim() == key)
            .and_then(|(_, v)| non_empty(v))
    };
    let os_build = match (value("os_version"), value("os_revision")) {
        (Some(version), Some(revision)) => Some(format!("{version}.{revision}")),
        (version, _) => version,
    };
    OsFacts {
        os: value("os"),
        os_build,
        cpu_model: value("cpu_model"),
        ram_bytes: value("ram_bytes").and_then(|v| v.parse().ok()).filter(|&b| b > 0),
        realtime_av: value("realtime_av").and_then(|v| match v.to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }),
        display_hz: value("display_hz").and_then(|v| v.parse().ok()).filter(|&hz| hz > 0),
        process_priority: value("process_priority"),
        cpu_load_percent: value("cpu_load_percent").and_then(|v| v.parse().ok()),
    }
}

// ---------------------------------------------------------------------------------------
// Linux
// ---------------------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn os_facts(logical_cores: u32) -> OsFacts {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    OsFacts {
        os: read("/etc/os-release").and_then(|s| parse_os_release_pretty_name(&s)),
        os_build: read("/proc/sys/kernel/osrelease").and_then(|s| non_empty(&s)),
        cpu_model: read("/proc/cpuinfo").and_then(|s| parse_cpuinfo_model(&s)),
        ram_bytes: read("/proc/meminfo").and_then(|s| parse_meminfo_total_bytes(&s)),
        // No standard real-time scanner to ask; the refresh rate needs a compositor query.
        realtime_av: None,
        display_hz: None,
        process_priority: run_command("ps", &["-o", "ni=", "-p", &std::process::id().to_string()])
            .and_then(|s| non_empty(&s))
            .map(|nice| format!("nice {nice}")),
        cpu_load_percent: read("/proc/loadavg")
            .and_then(|s| parse_loadavg_percent(&s, logical_cores)),
    }
}

/// `PRETTY_NAME` from `/etc/os-release`, without its quotes.
#[cfg(any(target_os = "linux", test))]
fn parse_os_release_pretty_name(os_release: &str) -> Option<String> {
    os_release
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
        .and_then(|v| non_empty(v.trim().trim_matches(|c| c == '"' || c == '\'')))
}

/// The CPU model from `/proc/cpuinfo`: the first `model name` (x86, 32-bit Arm). The arm64
/// kernel prints no model name, only the identification register fields of each core; then
/// the first core's fields as the kernel reports them, e.g.
/// `CPU implementer 0x41, part 0xd40, variant 0x1, revision 1` (an Arm Neoverse V1). They
/// identify the core design, which is what a baseline is compared on.
#[cfg(any(target_os = "linux", test))]
fn parse_cpuinfo_model(cpuinfo: &str) -> Option<String> {
    let first = |name: &str| {
        cpuinfo
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.trim() == name)
            .and_then(|(_, value)| non_empty(value))
    };
    if let Some(model) = first("model name") {
        return Some(model);
    }
    let implementer = first("CPU implementer")?;
    let part = first("CPU part")?;
    let mut model = format!("CPU implementer {implementer}, part {part}");
    for (label, field) in [("variant", "CPU variant"), ("revision", "CPU revision")] {
        if let Some(value) = first(field) {
            model.push_str(&format!(", {label} {value}"));
        }
    }
    Some(model)
}

/// `MemTotal` from `/proc/meminfo`, converted from kB to bytes.
#[cfg(any(target_os = "linux", test))]
fn parse_meminfo_total_bytes(meminfo: &str) -> Option<u64> {
    let rest = meminfo.lines().find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kib: u64 = rest.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
}

/// The 1-minute load average from `/proc/loadavg` as a percentage of `logical_cores`.
#[cfg(any(target_os = "linux", test))]
fn parse_loadavg_percent(loadavg: &str, logical_cores: u32) -> Option<u32> {
    let one_minute: f64 = loadavg.split_whitespace().next()?.parse().ok()?;
    if logical_cores == 0 || !one_minute.is_finite() || one_minute < 0.0 {
        return None;
    }
    // Bounded: a load average is far below u32::MAX percent of the core count.
    Some((one_minute / f64::from(logical_cores) * 100.0).round() as u32)
}

// ---------------------------------------------------------------------------------------
// macOS
// ---------------------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn os_facts(_logical_cores: u32) -> OsFacts {
    let query =
        |program: &str, args: &[&str]| run_command(program, args).and_then(|s| non_empty(&s));
    let pid = std::process::id().to_string();
    OsFacts {
        os: macos_name(
            query("sw_vers", &["-productName"]).as_deref(),
            query("sw_vers", &["-productVersion"]).as_deref(),
        ),
        os_build: macos_build(
            query("sw_vers", &["-productVersion"]).as_deref(),
            query("sw_vers", &["-buildVersion"]).as_deref(),
        ),
        cpu_model: query("sysctl", &["-n", "machdep.cpu.brand_string"]),
        ram_bytes: query("sysctl", &["-n", "hw.memsize"]).and_then(|s| s.parse().ok()),
        // No standard real-time scanner to ask; the refresh rate needs a CoreGraphics query.
        realtime_av: None,
        display_hz: None,
        process_priority: query("ps", &["-o", "ni=", "-p", &pid])
            .map(|nice| format!("nice {nice}")),
        cpu_load_percent: None,
    }
}

/// `macOS 15.1` from the `sw_vers` product name and version.
#[cfg(any(target_os = "macos", test))]
fn macos_name(product: Option<&str>, version: Option<&str>) -> Option<String> {
    match (product, version) {
        (Some(product), Some(version)) => Some(format!("{product} {version}")),
        (Some(product), None) => Some(product.to_owned()),
        (None, _) => None,
    }
}

/// `15.1 (24B83)` from the `sw_vers` product version and build version.
#[cfg(any(target_os = "macos", test))]
fn macos_build(version: Option<&str>, build: Option<&str>) -> Option<String> {
    match (version, build) {
        (Some(version), Some(build)) => Some(format!("{version} ({build})")),
        (Some(only), None) | (None, Some(only)) => Some(only.to_owned()),
        (None, None) => None,
    }
}

// ---------------------------------------------------------------------------------------
// Anything else: only the facts std provides.
// ---------------------------------------------------------------------------------------

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn os_facts(_logical_cores: u32) -> OsFacts {
    OsFacts::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Brief requirement 4: on this machine the collector finds the facts a result must
    /// carry. A failure here means a collector is broken on this platform, not that the
    /// test is too strict.
    #[test]
    fn collect_finds_the_required_facts_on_this_machine() {
        let info = MachineInfo::collect();
        println!("{info:#?}");
        for (name, value) in [
            ("os", &info.os),
            ("os_build", &info.os_build),
            ("arch", &info.arch),
            ("cpu_model", &info.cpu_model),
            ("rustc", &info.rustc),
            ("target", &info.target),
            ("profile", &info.profile),
            ("opt_level", &info.opt_level),
            ("git_commit", &info.git_commit),
            ("codegen_units", &info.codegen_units),
        ] {
            assert!(!value.trim().is_empty(), "{name} is empty");
            assert_ne!(value, UNKNOWN, "{name} could not be determined");
        }
        assert!(info.logical_cores > 0, "logical_cores");
        // Anything that runs this toolchain has at least 256 MiB.
        assert!(info.ram_bytes >= 256 * 1024 * 1024, "ram_bytes = {}", info.ram_bytes);
        assert!(info.rustc.starts_with("rustc "), "rustc = {}", info.rustc);
        assert!(info.target.contains(&info.arch), "target {} vs arch {}", info.target, info.arch);
        assert_eq!(info.git_commit.len(), 40, "git_commit = {}", info.git_commit);
        assert!(info.git_commit.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(info.git_dirty.is_some(), "git_dirty");
        assert_eq!(info.debug_assertions, cfg!(debug_assertions));
    }

    #[cfg(windows)]
    #[test]
    fn collect_finds_the_windows_only_facts() {
        let info = MachineInfo::collect();
        assert!(info.os.contains("Windows"), "os = {}", info.os);
        assert!(info.os_build.starts_with("10.0."), "os_build = {}", info.os_build);
        assert!(info.process_priority.is_some(), "process_priority");
        assert!(info.cpu_load_percent.is_none_or(|p| p <= 100), "{:?}", info.cpu_load_percent);
        // Defender state, refresh rate, and the load sample depend on the machine
        // (third-party AV, headless session), so they are reported, not required.
        println!(
            "realtime_av = {:?}, display_hz = {:?}, cpu_load_percent = {:?}",
            info.realtime_av, info.display_hz, info.cpu_load_percent
        );
    }

    /// WP M0-12 required test 4: no child of the collector may open a window. The flag is
    /// checked on the builder; the next test checks its effect on a real child.
    #[test]
    fn every_child_process_is_built_without_a_window() {
        let spec = ChildSpec::new("git", &["status"]);
        assert_eq!(spec.program, "git");
        assert_eq!(spec.args, ["status"]);
        if cfg!(windows) {
            assert_eq!(spec.creation_flags & CREATE_NO_WINDOW, CREATE_NO_WINDOW);
            assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
        } else {
            assert_eq!(spec.creation_flags, 0);
        }
        // The command carries the program and the arguments of the spec.
        let command = spec.command();
        assert_eq!(command.get_program(), "git");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["status"]);

        // Nothing else in this module may build a process: every query goes through
        // `ChildSpec::command`, which applies the flags.
        let source = include_str!("machine.rs");
        let product = source.split("#[cfg(test)]\nmod tests").next().unwrap_or_default();
        assert_eq!(product.matches("Command::new(").count(), 1, "a second process builder exists");
        assert_eq!(product.matches(".spawn()").count(), 1, "a second spawn site exists");
        assert!(product.contains("ChildSpec::new(program, args).command().spawn()"));
        assert!(product.contains("command.creation_flags(self.creation_flags);"));
    }

    /// STATUS F-53: a PowerShell that was itself started with a policy switch (the tool that
    /// runs a build often is) hands that policy to its children in the environment. No query
    /// of this module inherits it, and nothing else about the environment changes.
    #[test]
    fn no_child_process_inherits_a_process_scope_policy() {
        for spec in
            [ChildSpec::new("powershell.exe", &["-Command", "1"]), ChildSpec::new("git", &[])]
        {
            let command = spec.command();
            let changes: Vec<_> = command
                .get_envs()
                .map(|(name, value)| (name.to_string_lossy().into_owned(), value.is_some()))
                .collect();
            assert_eq!(changes, [("PSExecutionPolicyPreference".to_owned(), false)], "{spec:?}");
        }
    }

    /// A query that cannot run says why, so that the caller can print `SKIP: <reason>`.
    #[test]
    fn a_command_that_cannot_run_says_why() {
        let missing = try_command("console-bench-no-such-program", &[]).unwrap_err();
        assert!(
            missing.starts_with("console-bench-no-such-program could not be started: "),
            "{missing}"
        );
        let failed = try_command("git", &["console-bench-no-such-subcommand"]).unwrap_err();
        assert!(failed.starts_with("git ended with "), "{failed}");
        assert!(try_command("git", &["--version"]).unwrap().starts_with("git version"));
    }

    /// The effect of the flag, asked from inside a real child: it has no console window, or
    /// at most an invisible one. Nothing is opened to test this: without the flag the child
    /// would share this test's console, not create one.
    #[cfg(windows)]
    #[test]
    fn a_child_process_has_no_visible_console_window() {
        // No double quotes in the script, so command-line quoting cannot change it.
        let script = "$q = [char]34; \
            $sig = '[DllImport(' + $q + 'kernel32.dll' + $q + ')] \
            public static extern System.IntPtr GetConsoleWindow(); \
            [DllImport(' + $q + 'user32.dll' + $q + ')] \
            public static extern bool IsWindowVisible(System.IntPtr h);'; \
            $t = Add-Type -MemberDefinition $sig -Name ConsoleWindow -Namespace ConsoleBench \
            -PassThru; \
            $h = $t::GetConsoleWindow(); \
            'hwnd=' + $h.ToInt64(); \
            'visible=' + $t::IsWindowVisible($h)";
        let out = run_command(
            "powershell.exe",
            &["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script],
        );
        let Some(out) = out else {
            // Add-Type needs the C# compiler, which a locked-down machine may forbid.
            eprintln!("SKIPPED: Windows PowerShell could not run the console-window probe");
            return;
        };
        let value = |key: &str| {
            out.lines()
                .filter_map(|line| line.trim().split_once('='))
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.trim().to_owned())
        };
        let (Some(hwnd), Some(visible)) = (value("hwnd"), value("visible")) else {
            panic!("the probe printed no answer: {out:?}");
        };
        println!("console window of a child: hwnd={hwnd} visible={visible}");
        assert!(
            hwnd == "0" || visible.eq_ignore_ascii_case("false"),
            "the child has a visible console window: hwnd={hwnd} visible={visible}"
        );
    }

    /// Refreshing baselines must not make the tree look dirty; any other change must.
    #[test]
    fn the_dirty_check_ignores_the_baseline_directory_only() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("benchmarks");
        std::fs::create_dir_all(package.join("baselines").join("windows")).unwrap();
        let root_text = root.path().to_string_lossy();
        assert!(
            run_command("git", &["-C", &root_text, "init", "--quiet"]).is_some(),
            "git init failed in {root_text}"
        );
        // Nothing but the baseline directory: clean. There is no commit yet.
        std::fs::write(package.join("baselines").join("windows").join("m.json"), "{}").unwrap();
        assert_eq!(git_state(&package), (None, Some(false)));
        // A change in the package, or anywhere else in the repository: dirty.
        std::fs::write(package.join("lib.rs"), "// change").unwrap();
        assert_eq!(git_state(&package).1, Some(true));
        std::fs::remove_file(package.join("lib.rs")).unwrap();
        assert_eq!(git_state(&package).1, Some(false));
        std::fs::write(root.path().join("elsewhere.rs"), "// change").unwrap();
        assert_eq!(git_state(&package).1, Some(true));
    }

    /// A change applied to a machine record in a table-driven test.
    type Change = fn(&mut MachineInfo);

    fn known() -> MachineInfo {
        crate::result::testing::machine()
    }

    #[test]
    fn an_identity_is_unknown_when_any_identifying_fact_is_missing() {
        assert_eq!(known().unknown_identity_fact(), None);
        let cases: [(&str, Change); 7] = [
            ("cpu_model", |m| m.cpu_model = UNKNOWN.into()),
            ("cpu_model", |m| m.cpu_model = "  ".into()),
            ("logical_cores", |m| m.logical_cores = 0),
            ("os", |m| m.os = String::new()),
            ("os", |m| m.os = UNKNOWN.into()),
            ("os_build", |m| m.os_build = UNKNOWN.into()),
            ("os_build", |m| m.os_build = String::new()),
        ];
        for (fact, change) in cases {
            let mut m = known();
            change(&mut m);
            assert_eq!(m.unknown_identity_fact(), Some(fact));
        }
        // Facts that do not identify the machine may be unknown.
        let mut m = known();
        m.ram_bytes = 0;
        m.realtime_av = None;
        m.display_hz = None;
        assert_eq!(m.unknown_identity_fact(), None);
    }

    #[test]
    fn only_the_windows_form_of_an_os_build_has_an_update_revision() {
        let parts = |os_build: &str| {
            let mut m = known();
            m.os_build = os_build.into();
            let (build, revision) = m.os_build_parts();
            (build.to_owned(), revision.map(str::to_owned))
        };
        assert_eq!(parts("10.0.19045.6466"), ("10.0.19045".into(), Some("6466".into())));
        assert_eq!(parts(" 10.0.26100.1 "), ("10.0.26100".into(), Some("1".into())));
        // Without a revision (the registry value was missing): the build alone.
        assert_eq!(parts("10.0.19045"), ("10.0.19045".into(), None));
        // Linux kernel releases and macOS versions are compared whole.
        for whole in ["6.8.0-45-generic", "6.8.0.45-generic", "15.1 (24B83)", "1.2.3", "a.b.c.d"] {
            assert_eq!(parts(whole), (whole.into(), None), "{whole}");
        }
        assert_eq!(parts("10.0.19045."), ("10.0.19045.".into(), None));
        assert_eq!(parts("1.2.3.4.5"), ("1.2.3.4.5".into(), None));
    }

    #[test]
    fn a_missing_program_or_failing_command_is_not_an_error() {
        assert_eq!(run_command("console-bench-no-such-program", &[]), None);
        // `git` exists on every development machine; an unknown subcommand exits non-zero.
        assert_eq!(run_command("git", &["console-bench-no-such-subcommand"]), None);
        assert_eq!(git_state(Path::new("/console-bench/no/such/dir")), (None, None));
    }

    #[test]
    fn windows_report_is_parsed() {
        let report = "os=Microsoft Windows 10 Home\r\nos_version=10.0.19045\r\nos_revision=5131\r\n\
                      cpu_model=AMD Ryzen 5 5600X 6-Core Processor             \r\n\
                      cpu_load_percent=17\r\nram_bytes=17096318976\r\ndisplay_hz=144\r\n\
                      realtime_av=True\r\nprocess_priority=BelowNormal\r\n";
        assert_eq!(
            parse_windows_report(report),
            OsFacts {
                os: Some("Microsoft Windows 10 Home".into()),
                os_build: Some("10.0.19045.5131".into()),
                cpu_model: Some("AMD Ryzen 5 5600X 6-Core Processor".into()),
                ram_bytes: Some(17_096_318_976),
                realtime_av: Some(true),
                display_hz: Some(144),
                process_priority: Some("BelowNormal".into()),
                cpu_load_percent: Some(17),
            }
        );
    }

    /// What a policy refuses inside the query is listed for the `SKIP` lines, once each.
    #[test]
    fn windows_report_errors_are_listed_once_each() {
        let refused = "File C:\\Windows\\system32\\WindowsPowerShell\\v1.0\\Modules\\Defender\\Defender.psd1 \
                       cannot be loaded because running scripts is disabled on this system. For \
                       more information, see about_Execution_Policies at \
                       https:/go.microsoft.com/fwlink/?LinkID=135170.";
        let report = format!(
            "os=Microsoft Windows 10 Home\r\nrealtime_av=\r\nerror={refused}\r\n\
             error=Access is denied. \r\nerror={refused}\r\nerror=\r\nerror =a=b\r\n"
        );
        // A message keeps its own `=`; a repeated and an empty message are dropped.
        assert_eq!(parse_windows_errors(&report), [refused, "Access is denied.", "a=b"]);
        // The facts that were collected are still read.
        let facts = parse_windows_report(&report);
        assert_eq!(facts.os.as_deref(), Some("Microsoft Windows 10 Home"));
        assert_eq!(facts.realtime_av, None);

        assert_eq!(parse_windows_errors("os=x\ncpu_model=y\n"), Vec::<String>::new());
        let many: String = (0..9).map(|n| format!("error=e{n}\n")).collect();
        assert_eq!(parse_windows_errors(&many), ["e0", "e1", "e2", "e3", "e4"]);
    }

    #[test]
    fn windows_report_with_missing_values_leaves_them_undetermined() {
        // Defender cmdlets unavailable, headless session, registry value missing.
        let report = "os=Microsoft Windows Server 2022\nos_version=10.0.20348\nos_revision=\n\
                      cpu_model=\ncpu_load_percent=\nram_bytes=0\ndisplay_hz=\nrealtime_av=\n\
                      process_priority=\n";
        assert_eq!(
            parse_windows_report(report),
            OsFacts {
                os: Some("Microsoft Windows Server 2022".into()),
                os_build: Some("10.0.20348".into()),
                ..OsFacts::default()
            }
        );
        assert_eq!(parse_windows_report(""), OsFacts::default());
        assert_eq!(parse_windows_report("realtime_av=False").realtime_av, Some(false));
        assert_eq!(parse_windows_report("realtime_av=maybe").realtime_av, None);
    }

    #[test]
    fn linux_sources_are_parsed() {
        let os_release =
            "NAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\n";
        assert_eq!(parse_os_release_pretty_name(os_release).as_deref(), Some("Ubuntu 24.04.1 LTS"));
        assert_eq!(parse_os_release_pretty_name("NAME=x\n"), None);

        let cpuinfo = "processor\t: 0\nvendor_id\t: GenuineIntel\n\
                       model name\t: Intel(R) Xeon(R) Platinum 8370C CPU @ 2.80GHz\n\
                       processor\t: 1\nmodel name\t: other\n";
        assert_eq!(
            parse_cpuinfo_model(cpuinfo).as_deref(),
            Some("Intel(R) Xeon(R) Platinum 8370C CPU @ 2.80GHz")
        );
        assert_eq!(parse_cpuinfo_model("processor\t: 0\nBogoMIPS\t: 50.00\n"), None);
        // arm64 (an AWS Graviton3 core): no model name, the identification fields instead.
        let arm64 = "processor\t: 0\nBogoMIPS\t: 2100.00\nFeatures\t: fp asimd evtstrm\n\
                     CPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: 0x1\n\
                     CPU part\t: 0xd40\nCPU revision\t: 1\n\n\
                     processor\t: 1\nCPU implementer\t: 0x41\nCPU part\t: 0xd4f\n";
        assert_eq!(
            parse_cpuinfo_model(arm64).as_deref(),
            Some("CPU implementer 0x41, part 0xd40, variant 0x1, revision 1")
        );
        let partial = "CPU implementer\t: 0x41\nCPU part\t: 0xd0c\n";
        assert_eq!(
            parse_cpuinfo_model(partial).as_deref(),
            Some("CPU implementer 0x41, part 0xd0c")
        );
        assert_eq!(parse_cpuinfo_model("CPU implementer\t: 0x41\n"), None);

        let meminfo = "MemTotal:       16303428 kB\nMemFree:         1234 kB\n";
        assert_eq!(parse_meminfo_total_bytes(meminfo), Some(16_303_428 * 1024));
        assert_eq!(parse_meminfo_total_bytes("MemFree: 1 kB\n"), None);
        assert_eq!(parse_meminfo_total_bytes("MemTotal: lots\n"), None);

        assert_eq!(parse_loadavg_percent("3.00 1.00 0.50 2/345 6789\n", 12), Some(25));
        assert_eq!(parse_loadavg_percent("0.00 0.00 0.00 1/1 1\n", 4), Some(0));
        assert_eq!(parse_loadavg_percent("3.00 1.00 0.50 2/345 6789\n", 0), None);
        assert_eq!(parse_loadavg_percent("", 4), None);
    }

    #[test]
    fn macos_sources_are_combined() {
        assert_eq!(macos_name(Some("macOS"), Some("15.1")).as_deref(), Some("macOS 15.1"));
        assert_eq!(macos_name(Some("macOS"), None).as_deref(), Some("macOS"));
        assert_eq!(macos_name(None, Some("15.1")), None);
        assert_eq!(macos_build(Some("15.1"), Some("24B83")).as_deref(), Some("15.1 (24B83)"));
        assert_eq!(macos_build(None, Some("24B83")).as_deref(), Some("24B83"));
        assert_eq!(macos_build(None, None), None);
    }
}
