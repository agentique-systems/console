//! Machine and build facts recorded next to every benchmark result (spec §2.4: "Every result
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

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Placeholder for a text fact that could not be determined.
pub const UNKNOWN: &str = "unknown";

/// Upper bound for one external query. The Windows CIM query takes 1–4 s cold.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);

/// How long to wait for a finished command's output to be drained.
const READER_GRACE: Duration = Duration::from_secs(2);

/// Hardware, OS, and build facts of the machine a benchmark ran on (spec §2.4).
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
    /// Whether the working tree had uncommitted changes; `null` when unknown.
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

/// Runs `program` with `args` and returns its stdout when it exits successfully within
/// [`COMMAND_TIMEOUT`]. The child is killed on timeout, so a hanging tool cannot hang a
/// benchmark run.
fn run_command(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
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
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    // The child has exited, so its end of the pipe is closed and the reader finishes at
    // once. The bound only guards against a grandchild that inherited the pipe and lives on.
    let bytes = rx.recv_timeout(READER_GRACE).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// `(HEAD commit, working tree dirty)` of the repository containing `dir`.
fn git_state(dir: &Path) -> (Option<String>, Option<bool>) {
    let dir = dir.to_string_lossy();
    let commit = run_command("git", &["-C", &dir, "rev-parse", "HEAD"])
        .map(|out| out.trim().to_owned())
        .filter(|s| !s.is_empty());
    let dirty = run_command("git", &["-C", &dir, "status", "--porcelain"])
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
exit 0
";

#[cfg(windows)]
fn os_facts(_logical_cores: u32) -> OsFacts {
    let script = WINDOWS_QUERY
        .replace("{PID}", &std::process::id().to_string())
        .lines()
        .collect::<Vec<_>>()
        .join("; ");
    run_command(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ],
    )
    .map(|out| parse_windows_report(&out))
    .unwrap_or_default()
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

/// The first `model name` from `/proc/cpuinfo` (absent on some non-x86 kernels).
#[cfg(any(target_os = "linux", test))]
fn parse_cpuinfo_model(cpuinfo: &str) -> Option<String> {
    cpuinfo
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.trim() == "model name")
        .and_then(|(_, value)| non_empty(value))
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
