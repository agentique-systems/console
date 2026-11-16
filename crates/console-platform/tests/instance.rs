//! Process tests for `console_platform::instance` (spec §6.7 "Single instance": exactly one
//! daemon per user per release channel).
//!
//! The lock holder is this test binary, re-executed in a helper role; see `proc/mod.rs`. Every
//! test uses a channel of its own, so tests never meet each other or an installed Console.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use console_platform::dirs::Dirs;
use console_platform::instance::InstanceLock;
use console_protocol::Channel;

mod proc;

use proc::{ChildGuard, Lines};

const CHANNEL_ENV: &str = "CONSOLE_PLATFORM_TEST_CHANNEL";
const ROOT_ENV: &str = "CONSOLE_PLATFORM_TEST_ROOT";

/// Entry point of the helper processes. A normal test run passes straight through.
#[test]
fn helper_entry() {
    let Some(role) = proc::role() else { return };
    let channel: Channel = std::env::var(CHANNEL_ENV).expect("channel").parse().expect("channel");
    let root = PathBuf::from(std::env::var_os(ROOT_ENV).expect("root"));
    let lock = InstanceLock::acquire(&channel, &Dirs::under_root(&root, &channel));
    match &lock {
        Ok(Some(_)) => println!("{}lock acquired", proc::MARK),
        Ok(None) => println!("{}lock busy", proc::MARK),
        Err(error) => println!("{}lock error {error}", proc::MARK),
    }
    if role == "lock-hold" {
        // Hold the lock until the parent closes our standard input or kills us.
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
    }
    // Exit without dropping `lock`: releasing it is the operating system's job here.
    std::process::exit(0);
}

/// Starts a helper that tries to take the lock, and returns it with its report.
fn start_helper(role: &str, channel: &Channel, root: &Path) -> (ChildGuard, String) {
    let mut command = proc::self_command(role);
    command
        .env(CHANNEL_ENV, channel.as_str())
        .env(ROOT_ENV, root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ChildGuard(command.spawn().unwrap());
    let stdout = Lines::spawn(child.0.stdout.take().unwrap());
    let report = stdout.next_marked("lock", Duration::from_secs(60)).expect("helper report");
    (child, report)
}

/// A temporary root for [`Dirs::under_root`]. On Linux and macOS it is private to the user, as
/// the real parents of the runtime directory are (`$XDG_RUNTIME_DIR`, `/run/user/<uid>`):
/// `<root>/run` is refused under a parent that others can write (ADR-019), and a plain
/// `tempfile::tempdir()` is created `0777 & !umask`, group-writable under `umask 002`.
fn private_root() -> tempfile::TempDir {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = std::fs::Permissions::from_mode(0o700);
        let root = tempfile::Builder::new().permissions(mode).tempdir().unwrap();
        let mode = std::fs::metadata(root.path()).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700, "the umask removed owner bits");
        root
    }
    #[cfg(not(unix))]
    {
        tempfile::tempdir().unwrap()
    }
}

/// Acquires the lock, allowing the system a moment to finish tearing down a process that has
/// just ended.
fn acquire_soon(channel: &Channel, dirs: &Dirs) -> Option<InstanceLock> {
    let mut lock = None;
    proc::wait_until(Duration::from_secs(5), || {
        lock = InstanceLock::acquire(channel, dirs).unwrap();
        lock.is_some()
    });
    lock
}

/// Brief test 4: a second acquire in another process returns `Ok(None)`; after the holder
/// exits, acquire succeeds.
#[test]
fn second_process_is_refused_until_the_holder_exits() {
    let root = private_root();
    let channel = proc::unique_channel();
    let dirs = Dirs::under_root(root.path(), &channel);

    let (mut holder, report) = start_helper("lock-hold", &channel, root.path());
    assert_eq!(report, "lock acquired");

    // This test process is a second process…
    assert!(InstanceLock::acquire(&channel, &dirs).unwrap().is_none());
    // …and so is a third one.
    let (mut contender, report) = start_helper("lock-try", &channel, root.path());
    assert_eq!(report, "lock busy");
    assert!(contender.wait_timeout(Duration::from_secs(30)).is_some());
    // A failed attempt must not disturb the holder.
    assert!(InstanceLock::acquire(&channel, &dirs).unwrap().is_none());

    // The holder exits normally, without releasing the lock explicitly.
    drop(holder.0.stdin.take());
    let status = holder.wait_timeout(Duration::from_secs(30)).expect("holder exits");
    assert!(status.success());
    assert!(acquire_soon(&channel, &dirs).is_some(), "lock not released on process exit");
}

/// Brief tests 4 and 8: the lock is released when the holder is killed.
#[test]
fn lock_is_released_when_the_holder_is_killed() {
    let root = private_root();
    let channel = proc::unique_channel();
    let dirs = Dirs::under_root(root.path(), &channel);

    let (mut holder, report) = start_helper("lock-hold", &channel, root.path());
    assert_eq!(report, "lock acquired");
    assert!(InstanceLock::acquire(&channel, &dirs).unwrap().is_none());

    holder.0.kill().unwrap();
    holder.0.wait().unwrap();
    let lock = acquire_soon(&channel, &dirs);
    assert!(lock.is_some(), "lock not released when the holder was killed");

    // And the new holder is a real holder.
    let (_contender, report) = start_helper("lock-try", &channel, root.path());
    assert_eq!(report, "lock busy");
}

/// Brief test 4: different channels do not conflict (spec §6.7: stable and preview run side
/// by side).
#[test]
fn different_channels_do_not_conflict() {
    let root = private_root();
    let (first, second) = (proc::unique_channel(), proc::unique_channel());
    let first_lock = InstanceLock::acquire(&first, &Dirs::under_root(root.path(), &first));
    let second_lock = InstanceLock::acquire(&second, &Dirs::under_root(root.path(), &second));
    assert!(first_lock.unwrap().is_some());
    assert!(second_lock.unwrap().is_some());
}

/// The lock excludes a second holder inside one process too, on whatever thread, and dropping
/// it releases it.
#[test]
fn second_acquire_in_the_same_process_is_refused_until_drop() {
    let root = private_root();
    let channel = proc::unique_channel();
    let dirs = Dirs::under_root(root.path(), &channel);

    // Taken on a thread that ends at once: the lock belongs to the process, not the thread.
    let lock = std::thread::scope(|scope| {
        scope.spawn(|| InstanceLock::acquire(&channel, &dirs).unwrap()).join().unwrap()
    })
    .expect("first acquire");
    assert!(InstanceLock::acquire(&channel, &dirs).unwrap().is_none());
    drop(lock);
    assert!(InstanceLock::acquire(&channel, &dirs).unwrap().is_some());
}

/// Whether a mutex with this name exists.
#[cfg(windows)]
fn mutex_exists(name: &str) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
    use windows::core::HSTRING;

    // SAFETY: the name is a NUL-terminated string that outlives the call.
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &HSTRING::from(name)) } {
        Ok(handle) => {
            // SAFETY: the handle was just opened and is closed exactly once.
            unsafe { CloseHandle(handle) }.unwrap();
            true
        }
        Err(_) => false,
    }
}

/// Spec §6.7 with the lead's amendment: on Windows the lock is a named mutex in the session
/// namespace, `Local\console-<channel>-<user SID hash>`, with the same hash as the channel's
/// pipe name.
#[cfg(windows)]
#[test]
fn windows_lock_is_a_named_mutex_with_the_pipe_names_user_hash() {
    let root = tempfile::tempdir().unwrap();
    let channel = proc::unique_channel();
    let dirs = Dirs::under_root(root.path(), &channel);

    let pipe = console_platform::ipc::endpoint_name(&channel).unwrap();
    let object = pipe.strip_prefix(r"\\.\pipe\").expect("a pipe name");
    let hash = object.strip_prefix(&format!("console-{channel}-")).expect("channel in the name");
    assert_eq!(hash.len(), 16, "{pipe}");
    assert!(hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{pipe}");
    let name = format!(r"Local\console-{channel}-{hash}");

    assert!(!mutex_exists(&name));
    let lock = InstanceLock::acquire(&channel, &dirs).unwrap().expect("acquire");
    assert_eq!(lock.name(), name);
    assert!(mutex_exists(&name));
    // The spec's literal name, without the user, is not used.
    assert!(!mutex_exists(&format!(r"Local\console-{channel}")));
    drop(lock);
    assert!(!mutex_exists(&name));
    // No lock file and no runtime directory on Windows: named objects only (spec §10.1).
    assert_eq!(dirs.runtime, None);
    assert!(!root.path().join("run").exists());
}

/// The build wrapper (`scripts/cargo-slot.ps1`) holds `Local\console-dev-slot-<n>`. With the
/// user hash in the name, the channel `dev-slot-1` no longer collides with it.
#[cfg(windows)]
#[test]
fn channel_dev_slot_does_not_collide_with_the_build_wrappers_mutex() {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};

    use windows::Win32::System::Threading::CreateMutexW;
    use windows::core::w;

    // Make sure the wrapper's name exists, whether or not a wrapper is running. Holding a
    // handle does not take ownership of the mutex, so a running wrapper is not disturbed.
    // SAFETY: a static NUL-terminated name and default security attributes.
    let wrapper = unsafe { CreateMutexW(None, false, w!(r"Local\console-dev-slot-1")) }.unwrap();
    // SAFETY: on success the handle is open and owned by this test.
    let _wrapper = unsafe { OwnedHandle::from_raw_handle(wrapper.0) };
    assert!(mutex_exists(r"Local\console-dev-slot-1"));

    let root = tempfile::tempdir().unwrap();
    let channel = Channel::new("dev-slot-1").unwrap();
    let dirs = Dirs::under_root(root.path(), &channel);
    let lock = InstanceLock::acquire(&channel, &dirs).unwrap();
    let lock = lock.expect("the wrapper's mutex must not count as a running daemon");
    assert!(lock.name().starts_with(r"Local\console-dev-slot-1-"), "{}", lock.name());
    // And it still excludes a second daemon on that channel.
    assert!(InstanceLock::acquire(&channel, &dirs).unwrap().is_none());
}

/// Spec §6.7 and §10.1: on Linux and macOS the lock is a file in the private runtime directory.
#[cfg(unix)]
#[test]
fn unix_lock_is_a_private_file_in_the_runtime_directory() {
    use std::os::unix::fs::PermissionsExt;

    let root = private_root();
    let channel = proc::unique_channel();
    let dirs = Dirs::under_root(root.path(), &channel);
    let runtime = dirs.runtime.clone().expect("runtime directory");

    let lock = InstanceLock::acquire(&channel, &dirs).unwrap().expect("acquire");
    let path = runtime.join(format!("{channel}.lock"));
    assert_eq!(lock.name(), path.display().to_string());
    assert_eq!(std::fs::metadata(&runtime).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), std::process::id().to_string());

    // The file stays after release (unlinking a lock file races with the next acquirer) and
    // can be locked again.
    drop(lock);
    assert!(path.exists());
    assert!(InstanceLock::acquire(&channel, &dirs).unwrap().is_some());
}

/// ADR-019: a runtime directory that is not private is refused, not repaired.
#[cfg(unix)]
#[test]
fn unix_lock_refuses_a_runtime_directory_that_is_not_private() {
    use std::os::unix::fs::PermissionsExt;

    use console_platform::dirs::DirsError;
    use console_platform::instance::InstanceError;

    let root = private_root();
    let channel = proc::unique_channel();
    let dirs = Dirs::under_root(root.path(), &channel);
    let runtime = dirs.runtime.clone().expect("runtime directory");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();

    let error = InstanceLock::acquire(&channel, &dirs).unwrap_err();
    assert!(
        matches!(
            &error,
            InstanceError::RuntimeDir(DirsError::InsecureRuntimeDir { path }) if *path == runtime
        ),
        "{error:?}"
    );
    assert_eq!(std::fs::metadata(&runtime).unwrap().permissions().mode() & 0o777, 0o755);
    assert!(!runtime.join(format!("{channel}.lock")).exists());
}

/// Without a runtime directory there is nowhere to put the lock file.
#[cfg(unix)]
#[test]
fn unix_lock_needs_a_runtime_directory() {
    use console_platform::instance::InstanceError;

    let root = tempfile::tempdir().unwrap();
    let channel = proc::unique_channel();
    let dirs = Dirs { runtime: None, ..Dirs::under_root(root.path(), &channel) };
    let error = InstanceLock::acquire(&channel, &dirs).unwrap_err();
    assert!(matches!(error, InstanceError::NoRuntimeDir), "{error:?}");
}
