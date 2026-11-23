//! The processes a scenario watches, read from `/proc` (Scenarios R and W: the session hosts,
//! the programs in them, and the daemon must be the same processes after a restart). Only on
//! the farm's disposable builder, as its standard user: the daemon this run's window started is
//! the only process a scenario ever ends, and only by its executable and its channel.

use std::collections::BTreeMap;
use std::path::Path;

/// A process: its command name and its start time (clock ticks after boot), which tell it from
/// a later process with the same ID.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Proc {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    pub(crate) comm: String,
    pub(crate) start: u64,
}

/// Every process whose command name is one of `names`, by `name/pid`.
pub(crate) fn named(names: &[&str]) -> BTreeMap<String, Proc> {
    let mut found = BTreeMap::new();
    for proc in all() {
        if names.contains(&proc.comm.as_str()) {
            found.insert(format!("{}/{}", proc.comm, proc.pid), proc);
        }
    }
    found
}

/// Every session host and every kernel (a session host's child), by `name/pid`.
pub(crate) fn hosts_and_kernels() -> BTreeMap<String, Proc> {
    let all = all();
    let hosts: Vec<u32> =
        all.iter().filter(|proc| proc.comm == "console-host").map(|proc| proc.pid).collect();
    all.into_iter()
        .filter(|proc| hosts.contains(&proc.pid) || hosts.contains(&proc.ppid))
        .map(|proc| (format!("{}/{}", proc.comm, proc.pid), proc))
        .collect()
}

/// Every process of the system that can be read.
pub(crate) fn all() -> Vec<Proc> {
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(stat)
        .collect()
}

/// The command name and start time of process `pid` (`/proc/<pid>/stat`).
pub(crate) fn stat(pid: u32) -> Option<Proc> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let comm = text[open + 1..close].to_owned();
    // Fields after the name: state is field 3, the parent field 4, the start time field 22.
    let fields: Vec<&str> = text[close + 2..].split_whitespace().collect();
    let ppid = fields.get(1)?.parse().ok()?;
    let start = fields.get(19)?.parse().ok()?;
    Some(Proc { pid, ppid, comm, start })
}

/// The daemons of `channel` that run `exe`: the processes whose executable is `exe` and whose
/// arguments name the channel.
pub(crate) fn daemons(exe: &Path, channel: &str) -> Vec<u32> {
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_owned());
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|path| path == exe)
                && std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|args| {
                    args.split(|byte| *byte == 0).any(|arg| arg == channel.as_bytes())
                })
        })
        .collect()
}

/// The processes that have `arg` among their arguments (a script's name).
pub(crate) fn with_arg(arg: &str) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|args| args.split(|byte| *byte == 0).any(|a| a == arg.as_bytes()))
        })
        .collect()
}

/// Ends process `pid` the hard way (`SIGKILL`), as a crash would.
pub(crate) fn kill(pid: u32) -> bool {
    super::desktop::succeeds("kill", &["-KILL", &pid.to_string()])
}

/// The CPU time process `pid` used so far, user and system, in clock ticks (100 a second).
pub(crate) fn cpu_ticks(pid: u32) -> u64 {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return 0 };
    let Some(close) = text.rfind(')') else { return 0 };
    // After the name: utime is field 14, stime field 15.
    let fields: Vec<&str> = text[close + 2..].split_whitespace().collect();
    let field = |at: usize| fields.get(at).and_then(|f| f.parse::<u64>().ok()).unwrap_or(0);
    field(11) + field(12)
}

/// The CPU time of thread `tid` of process `pid` so far (its main thread: `tid == pid`), user
/// and system, in clock ticks (100 a second).
pub(crate) fn thread_cpu_ticks(pid: u32, tid: u32) -> u64 {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")) else {
        return 0;
    };
    let Some(close) = text.rfind(')') else { return 0 };
    let fields: Vec<&str> = text[close + 2..].split_whitespace().collect();
    let field = |at: usize| fields.get(at).and_then(|f| f.parse::<u64>().ok()).unwrap_or(0);
    field(11) + field(12)
}

/// The resident memory of process `pid`, in bytes (`VmRSS`).
pub(crate) fn resident(pid: u32) -> u64 {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/status")) else { return 0 };
    text.lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .map_or(0, |kib| kib * 1024)
}

/// Every process that `names` gives and that is gone or another process now.
pub(crate) fn missing(
    before: &BTreeMap<String, Proc>,
    after: &BTreeMap<String, Proc>,
) -> Vec<String> {
    before
        .iter()
        .filter(|(key, proc)| after.get(*key).is_none_or(|now| now.start != proc.start))
        .map(|(key, _)| key.clone())
        .collect()
}
