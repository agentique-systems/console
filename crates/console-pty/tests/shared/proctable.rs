//! Looking at the process table without being fooled by a reused process id. Shared by the
//! `conpty` and `contract` test suites (included with `#[path]`).
//!
//! The tests ask one question of the process table: "which console hosts (`OpenConsole.exe`,
//! `conhost.exe`) are children of this test process?", one per pseudoconsole it has open. The
//! table links a process to its parent by the parent's **id**, and Windows reuses ids: a
//! process whose real parent exited long ago can carry an id that this test process was given
//! later, and would then be counted as its child. (Found by WP M1-06 on this machine.)
//!
//! Two rules keep the answer honest, and both are enforced here:
//!
//! 1. **Read only.** Nothing found through the process table is ever terminated, signalled,
//!    suspended, or otherwise acted upon. The tests end processes only through what they
//!    own: the session's Job Object and pseudoconsole (`ConptySession`, `Pty`).
//! 2. **A parent link counts only if the times agree** ([`is_child`]): the child must have
//!    been created no earlier than the parent, and no later than the moment the table was
//!    read. The parent here is the test process itself, which is running while it looks, so
//!    its own id cannot have been given to anybody else in the meantime.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{FILETIME, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// A point in time as Windows counts it: 100-nanosecond steps since 1601 (a `FILETIME`).
pub type Ticks = u64;

/// One process as the process table shows it, with its creation time if that could be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub pid: u32,
    /// The id the table gives as the parent's. Not proof of anything by itself.
    pub parent_pid: u32,
    pub name: String,
    /// When the process was created; `None` if it could not be opened (it is gone, or it
    /// belongs to somebody else).
    pub created: Option<Ticks>,
}

/// The process whose children are wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parent {
    pub pid: u32,
    pub created: Ticks,
}

/// Whether `entry` really is a child of `parent`, given that the table was read at
/// `table_read_at`: the table names the parent's id, **and** the entry was created while
/// the parent existed. An entry older than the parent carries a stale link to an id the
/// parent was given later; an entry newer than the table is a different process that got the
/// entry's id afterwards; an entry whose creation time is unknown proves nothing.
pub fn is_child(entry: &Entry, parent: Parent, table_read_at: Ticks) -> bool {
    entry.parent_pid == parent.pid
        && entry
            .created
            .is_some_and(|created| parent.created <= created && created <= table_read_at)
}

/// The children of `parent` in `table` whose name is one of `names` (ASCII case ignored), as
/// `(pid, name)`.
pub fn children_named(
    table: &[Entry],
    parent: Parent,
    table_read_at: Ticks,
    names: &[&str],
) -> Vec<(u32, String)> {
    table
        .iter()
        .filter(|entry| names.iter().any(|name| entry.name.eq_ignore_ascii_case(name)))
        .filter(|entry| is_child(entry, parent, table_read_at))
        .map(|entry| (entry.pid, entry.name.clone()))
        .collect()
}

fn ticks(time: FILETIME) -> Ticks {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// The creation time of the process behind `handle`.
fn created(handle: HANDLE) -> Option<Ticks> {
    let (mut creation, mut exit, mut kernel, mut user) =
        (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: the handle is open with query access; the four out-pointers are valid.
    unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) }.ok()?;
    Some(ticks(creation))
}

/// Now, in `FILETIME` steps.
fn now() -> Ticks {
    /// Seconds from 1601-01-01 to 1970-01-01.
    const EPOCH_GAP_SECONDS: u64 = 11_644_473_600;
    let since_1970 = SystemTime::now().duration_since(UNIX_EPOCH).expect("the clock is past 1970");
    (since_1970.as_secs() + EPOCH_GAP_SECONDS) * 10_000_000
        + u64::from(since_1970.subsec_nanos() / 100)
}

/// Console-host processes that are children of this test process, as `(pid, name)`. Every
/// pseudoconsole this process has open has exactly one. Read-only: the result is for
/// counting and for looking at (see the module documentation).
pub fn console_host_children() -> Vec<(u32, String)> {
    const HOSTS: [&str; 2] = ["OpenConsole.exe", "conhost.exe"];
    // SAFETY: the pseudo-handle of the current process is always valid.
    let own_created = created(unsafe { GetCurrentProcess() }).expect("this process's own times");
    let parent = Parent { pid: std::process::id(), created: own_created };

    // SAFETY: no preconditions; the snapshot handle is owned and closed by OwnedHandle.
    let snapshot = unsafe {
        let raw = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).expect("process snapshot");
        OwnedHandle::from_raw_handle(raw.0)
    };
    let table_read_at = now();
    let snapshot_handle = HANDLE(snapshot.as_raw_handle());
    let mut row =
        PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut table = Vec::new();
    // SAFETY: the snapshot handle is open and `row.dwSize` is set, as the API requires.
    let mut more = unsafe { Process32FirstW(snapshot_handle, &mut row) }.is_ok();
    while more {
        let len = row.szExeFile.iter().position(|&c| c == 0).unwrap_or(row.szExeFile.len());
        let name = String::from_utf16_lossy(&row.szExeFile[..len]);
        // Only candidates are opened: the rest of the machine's processes are not touched.
        if row.th32ParentProcessID == parent.pid
            && HOSTS.iter().any(|host| name.eq_ignore_ascii_case(host))
        {
            // SAFETY: no preconditions; a returned handle is open and owned by nobody else.
            // The access asked for allows reading times and nothing that changes the process.
            let opened = unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, row.th32ProcessID)
                    .ok()
                    .map(|handle| OwnedHandle::from_raw_handle(handle.0))
            };
            let created = opened.and_then(|handle| created(HANDLE(handle.as_raw_handle())));
            table.push(Entry {
                pid: row.th32ProcessID,
                parent_pid: row.th32ParentProcessID,
                name,
                created,
            });
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot_handle, &mut row) }.is_ok();
    }
    children_named(&table, parent, table_read_at, &HOSTS)
}

/// The rule, on fabricated process tables.
#[test]
fn a_parent_link_counts_only_if_the_times_agree() {
    let parent = Parent { pid: 4000, created: 1_000 };
    let table_read_at = 2_000;
    let entry = |pid: u32, parent_pid: u32, name: &str, created: Option<Ticks>| Entry {
        pid,
        parent_pid,
        name: name.to_owned(),
        created,
    };
    let table = [
        // A console host this process started.
        entry(4100, 4000, "OpenConsole.exe", Some(1_500)),
        // Created in the same clock tick as the parent, and as the table was read: still ours.
        entry(4101, 4000, "conhost.exe", Some(1_000)),
        entry(4102, 4000, "CONHOST.EXE", Some(2_000)),
        // The case found on this machine: an old console host of somebody else whose parent
        // is long gone, and whose parent id this process was given later.
        entry(4200, 4000, "conhost.exe", Some(999)),
        entry(4201, 4000, "conhost.exe", Some(5)),
        // A process that got a listed id after the table was read.
        entry(4300, 4000, "OpenConsole.exe", Some(2_001)),
        // Could not be opened: nothing is known about it.
        entry(4400, 4000, "conhost.exe", None),
        // Somebody else's children, and children of ours that are not console hosts.
        entry(4500, 4001, "conhost.exe", Some(1_500)),
        entry(4600, 4000, "cmd.exe", Some(1_500)),
    ];
    let hosts = ["OpenConsole.exe", "conhost.exe"];
    assert_eq!(
        children_named(&table, parent, table_read_at, &hosts),
        [
            (4100, "OpenConsole.exe".to_owned()),
            (4101, "conhost.exe".to_owned()),
            (4102, "CONHOST.EXE".to_owned()),
        ]
    );
    for stale in [&table[3], &table[4], &table[5], &table[6], &table[7]] {
        assert!(!is_child(stale, parent, table_read_at), "{stale:?}");
    }
    // The name and the link alone, which is all the old helper looked at, count seven.
    let by_link_alone = table
        .iter()
        .filter(|entry| entry.parent_pid == parent.pid && entry.name.to_lowercase() != "cmd.exe")
        .count();
    assert_eq!(by_link_alone, 7);
}

/// The real table can be read, and this process is not its own child.
#[test]
fn the_real_process_table_can_be_read() {
    let hosts = console_host_children();
    assert!(hosts.iter().all(|(pid, _)| *pid != std::process::id()), "{hosts:?}");
}
