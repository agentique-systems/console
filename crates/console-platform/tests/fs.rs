//! Contract tests for `console_platform::fs` (spec §10.1, §10.4, §14.1 "Platform adapters:
//! ... atomic publish under crash"). The same test code runs on every OS; the few tests that
//! need an OS-specific way to provoke or observe something are marked `cfg`.

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use console_platform::fs::{
    FsError, RetryPolicy, create_private_dir_all, create_private_file, is_private, is_transient,
    is_wsl_share, long_path_safe, publish_atomic, remove_file_retrying, retry_transient,
    write_atomic,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Names of the entries in `dir`, sorted.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A buffer is whole when it has the expected length and a single repeated byte.
fn is_whole(bytes: &[u8], len: usize) -> bool {
    bytes.len() == len && bytes.iter().all(|byte| *byte == bytes[0])
}

/// Small deterministic generator, so a failing run can be reproduced from its printed seed.
struct XorShift(u64);

impl XorShift {
    fn from_clock() -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
        XorShift(nanos | 1)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

/// Kills and reaps the child when dropped, so a failing assertion leaves nothing running.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// --- publish_atomic / write_atomic -------------------------------------------------------

#[test]
fn publish_replaces_an_existing_destination_and_consumes_the_temp_file() -> TestResult {
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("data.bin");
    let temp = dir.path().join("data.bin.new");
    fs::write(&dest, b"old contents")?;
    fs::write(&temp, b"new contents, longer than the old ones")?;

    publish_atomic(&temp, &dest)?;

    assert_eq!(fs::read(&dest)?, b"new contents, longer than the old ones");
    assert_eq!(names_in(dir.path()), ["data.bin"]);
    Ok(())
}

#[test]
fn publish_creates_a_destination_that_did_not_exist() -> TestResult {
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("fresh.bin");
    let temp = dir.path().join("fresh.tmp");
    fs::write(&temp, b"first version")?;

    publish_atomic(&temp, &dest)?;

    assert_eq!(fs::read(&dest)?, b"first version");
    assert_eq!(names_in(dir.path()), ["fresh.bin"]);
    Ok(())
}

/// The flush after the rename (`FlushFileBuffers` of the renamed file on Windows, `fsync` of
/// the parent on unix) reopens the destination: it must work for every replacement, below a
/// root longer than `MAX_PATH`, and leave the file private.
#[test]
fn publish_flushes_each_replacement_and_keeps_working() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut root = dir.path().to_path_buf();
    while root.as_os_str().len() <= 280 {
        root.push("a-directory-name-of-forty-characters-xx");
    }
    create_private_dir_all(&root)?;
    let dest = root.join("chunk.bin");
    for version in 0..20u8 {
        let temp = root.join(format!("chunk.{version}.tmp"));
        drop(create_private_file(&temp)?);
        fs::write(long_path_safe(&temp)?, vec![version; 1000 + usize::from(version)])?;
        publish_atomic(&temp, &dest)?;
        let now = fs::read(long_path_safe(&dest)?)?;
        assert!(now.len() == 1000 + usize::from(version) && now.iter().all(|b| *b == version));
        assert!(!long_path_safe(&temp)?.exists());
        assert!(is_private(&dest)?, "the flush must not change the permissions");
    }
    assert_eq!(names_in(&long_path_safe(&root)?), ["chunk.bin"]);
    Ok(())
}

#[test]
fn publish_of_a_missing_temp_file_fails_and_leaves_the_destination_alone() -> TestResult {
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("data.bin");
    fs::write(&dest, b"untouched")?;
    let temp = dir.path().join("never-written.tmp");

    let err = publish_atomic(&temp, &dest).unwrap_err();

    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(matches!(&err, FsError::Io { op: "flush", path, .. } if *path == temp), "{err:?}");
    assert!(err.to_string().contains("never-written.tmp"), "{err}");
    assert!(err.io_error().is_some());
    assert_eq!(fs::read(&dest)?, b"untouched");
    Ok(())
}

/// Required test 1: a reader that had the old file open still reads the old content, or the
/// publish waits for it (Windows). Either way nobody sees a torn file.
#[test]
fn a_reader_holding_the_old_file_reads_all_of_the_old_content() -> TestResult {
    const LEN: usize = 1 << 20;
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("data.bin");
    let temp = dir.path().join("data.tmp");
    fs::write(&dest, vec![b'A'; LEN])?;
    fs::write(&temp, vec![b'B'; LEN])?;

    let mut reader = File::open(&dest)?;
    let mut seen = vec![0u8; LEN / 2];
    reader.read_exact(&mut seen)?;
    let reading = thread::spawn(move || -> io::Result<Vec<u8>> {
        // Keep the old file open across the publish, then read the second half.
        thread::sleep(Duration::from_millis(100));
        reader.read_to_end(&mut seen)?;
        Ok(seen)
    });

    let started = Instant::now();
    publish_atomic(&temp, &dest)?;
    let publish_took = started.elapsed();
    let seen = reading.join().unwrap()?;

    assert!(is_whole(&seen, LEN) && seen[0] == b'A', "the reader saw a torn or new file");
    let now = fs::read(&dest)?;
    assert!(is_whole(&now, LEN) && now[0] == b'B', "the destination is not the new file");
    assert!(!temp.exists());
    // Informational: on Windows the rename waits for the reader; on unix it does not.
    println!("publish with an open reader took {publish_took:?}");
    Ok(())
}

#[test]
fn concurrent_readers_never_observe_a_torn_or_missing_file() -> TestResult {
    const LEN: usize = 256 * 1024;
    const ROUNDS: u8 = 40;
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("data.bin");
    write_atomic(&dest, &vec![0u8; LEN])?;

    static DONE: AtomicBool = AtomicBool::new(false);
    let reader_dest = dest.clone();
    let reading = thread::spawn(move || -> Result<u32, String> {
        let mut reads = 0;
        while !DONE.load(Ordering::Relaxed) {
            match fs::read(&reader_dest) {
                Ok(bytes) if is_whole(&bytes, LEN) => reads += 1,
                Ok(bytes) => return Err(format!("torn read of {} bytes", bytes.len())),
                // Windows may refuse an open for an instant while the rename is in flight.
                Err(err) if is_transient(&err) => {}
                Err(err) => return Err(format!("read failed: {err}")),
            }
            // Leave gaps so the Windows rename, which waits for readers, gets its turn.
            thread::sleep(Duration::from_millis(2));
        }
        Ok(reads)
    });

    let published: Result<(), FsError> =
        (1..=ROUNDS).try_for_each(|round| write_atomic(&dest, &vec![round; LEN]));
    DONE.store(true, Ordering::Relaxed);
    let reads = reading.join().unwrap()?;
    published?;

    assert!(reads > 0, "the reader never completed a read");
    assert_eq!(fs::read(&dest)?, vec![ROUNDS; LEN]);
    assert_eq!(names_in(dir.path()), ["data.bin"], "temporary files were left behind");
    Ok(())
}

#[test]
fn write_atomic_creates_then_replaces_and_the_file_is_private() -> TestResult {
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("settings.bin");

    write_atomic(&dest, b"one")?;
    assert_eq!(fs::read(&dest)?, b"one");
    write_atomic(&dest, b"two, replacing one")?;
    assert_eq!(fs::read(&dest)?, b"two, replacing one");
    write_atomic(&dest, b"")?;
    assert_eq!(fs::read(&dest)?, b"");

    assert!(is_private(&dest)?);
    assert_eq!(names_in(dir.path()), ["settings.bin"]);
    Ok(())
}

#[test]
fn write_atomic_into_a_missing_directory_fails_with_not_found() -> TestResult {
    let dir = tempfile::tempdir()?;
    let err = write_atomic(&dir.path().join("no-such-dir").join("f.bin"), b"x").unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
    assert!(names_in(dir.path()).is_empty());
    Ok(())
}

#[test]
fn write_atomic_cleans_up_its_temp_file_when_the_rename_fails() -> TestResult {
    let dir = tempfile::tempdir()?;
    // A directory cannot be replaced by a file, so the rename fails after the temp file was
    // written.
    let dest = dir.path().join("occupied");
    fs::create_dir(&dest)?;

    let err = write_atomic(&dest, b"x").unwrap_err();

    assert!(matches!(err, FsError::Io { op: "rename", .. }), "{err:?}");
    assert_eq!(names_in(dir.path()), ["occupied"], "the temporary file was left behind");
    assert!(dest.is_dir());
    Ok(())
}

#[test]
fn write_atomic_rejects_a_destination_without_a_file_name() {
    let err = write_atomic(Path::new(".."), b"x").unwrap_err();
    assert!(matches!(err, FsError::InvalidPath { .. }), "{err:?}");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(err.io_error().is_none());
}

// --- retries -----------------------------------------------------------------------------

/// Required test 2, first half: only transient errors are retried, the pauses stay within
/// the policy, and the last error is returned.
#[test]
fn retry_transient_sleeps_within_the_policy_and_returns_the_last_error() {
    let policy = RetryPolicy {
        attempts: 5,
        initial: Duration::from_millis(5),
        max: Duration::from_millis(20),
    };
    assert_eq!(policy.max_total_delay(), Duration::from_millis(5 + 10 + 20 + 20));

    let mut calls = 0u32;
    let started = Instant::now();
    let result: io::Result<()> = retry_transient(&policy, || {
        calls += 1;
        Err(io::Error::new(io::ErrorKind::Interrupted, format!("attempt {calls}")))
    });
    let elapsed = started.elapsed();

    assert_eq!(calls, 5);
    assert_eq!(result.unwrap_err().to_string(), "attempt 5");
    assert!(elapsed >= policy.max_total_delay(), "slept only {elapsed:?}");
    // Generous upper bound: scheduling can stretch a sleep, but not by seconds.
    assert!(elapsed < policy.max_total_delay() + Duration::from_secs(2), "slept {elapsed:?}");
}

#[test]
fn retry_transient_returns_a_permanent_error_immediately() {
    let mut calls = 0;
    let started = Instant::now();
    let result: io::Result<()> = retry_transient(&RetryPolicy::DEFAULT, || {
        calls += 1;
        Err(io::Error::from(io::ErrorKind::NotFound))
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!(calls, 1);
    assert!(started.elapsed() < RetryPolicy::DEFAULT.initial.max(Duration::from_millis(500)));
}

#[test]
fn retry_transient_stops_at_the_first_success() {
    let mut calls = 0;
    let value = retry_transient(&RetryPolicy::DEFAULT, || {
        calls += 1;
        if calls < 3 { Err(io::Error::from(io::ErrorKind::Interrupted)) } else { Ok(calls) }
    });
    assert_eq!(value.unwrap(), 3);
    assert_eq!(calls, 3);
}

#[test]
fn interrupted_is_transient_and_ordinary_failures_are_not() {
    assert!(is_transient(&io::Error::from(io::ErrorKind::Interrupted)));
    assert!(!is_transient(&io::Error::from(io::ErrorKind::NotFound)));
    assert!(!is_transient(&io::Error::from(io::ErrorKind::AlreadyExists)));
    assert!(!is_transient(&io::Error::other("no os code")));
}

#[cfg(windows)]
#[test]
fn windows_sharing_lock_and_access_errors_are_transient() {
    for code in [5, 32, 33] {
        assert!(is_transient(&io::Error::from_raw_os_error(code)), "code {code}");
    }
    // ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_FILE_EXISTS, ERROR_DISK_FULL,
    // ERROR_ALREADY_EXISTS.
    for code in [2, 3, 80, 112, 183] {
        assert!(!is_transient(&io::Error::from_raw_os_error(code)), "code {code}");
    }
}

#[cfg(unix)]
#[test]
fn unix_permission_errors_are_not_transient() {
    // EPERM, EACCES, EBUSY.
    for code in [1, 13, 16] {
        assert!(!is_transient(&io::Error::from_raw_os_error(code)), "code {code}");
    }
}

/// A scanner reading the destination without sharing write access (it shares delete) holds
/// it across the whole publish. The publish replaces it without waiting, flushes through its
/// own handle, and the reader keeps reading the old content to the end.
#[cfg(windows)]
#[test]
fn a_reader_of_the_destination_without_write_sharing_does_not_hold_up_the_publish() -> TestResult {
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_DELETE: u32 = 0x4;
    const LEN: usize = 256 * 1024;
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("chunk.bin");
    let temp = dir.path().join("chunk.tmp");
    fs::write(&dest, vec![b'A'; LEN])?;
    fs::write(&temp, vec![b'B'; LEN])?;

    let mut reader = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(&dest)?;
    let mut first_half = vec![0u8; LEN / 2];
    reader.read_exact(&mut first_half)?;
    // A writer of the destination is refused while the reader holds it.
    assert!(fs::OpenOptions::new().write(true).open(&dest).is_err(), "control: no write sharing");

    let started = Instant::now();
    publish_atomic(&temp, &dest)?;
    let took = started.elapsed();

    let mut rest = Vec::new();
    reader.read_to_end(&mut rest)?;
    first_half.extend(rest);
    assert!(is_whole(&first_half, LEN) && first_half[0] == b'A', "the reader keeps the old file");
    let now = fs::read(&dest)?;
    assert!(is_whole(&now, LEN) && now[0] == b'B', "the destination is the new file");
    assert!(!temp.exists());
    assert!(took < RetryPolicy::DEFAULT.max_total_delay(), "no retries were needed: {took:?}");
    drop(reader);
    Ok(())
}

/// Opens `path` the way an exclusive scanner does: nobody else may open, rename, or delete
/// it until the handle closes.
#[cfg(windows)]
fn hold_exclusively(path: &Path) -> File {
    use std::os::windows::fs::OpenOptionsExt as _;
    fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap()
}

/// Required test 2, second half: a real sharing violation is retried and the operation
/// succeeds once the other handle closes.
#[cfg(windows)]
#[test]
fn a_real_sharing_violation_on_delete_is_retried_until_the_handle_closes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("scanned.bin");
    fs::write(&path, b"being scanned")?;
    let holder = hold_exclusively(&path);

    let direct = fs::remove_file(&path).unwrap_err();
    assert_eq!(direct.raw_os_error(), Some(32), "expected ERROR_SHARING_VIOLATION: {direct}");
    assert!(is_transient(&direct));

    let started = Instant::now();
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        drop(holder);
    });
    remove_file_retrying(&path)?;
    let waited = started.elapsed();
    release.join().unwrap();

    assert!(waited >= Duration::from_millis(80), "it cannot have succeeded before the release");
    assert!(!path.exists());
    Ok(())
}

#[cfg(windows)]
#[test]
fn a_real_sharing_violation_on_rename_is_retried_until_the_handle_closes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("data.bin");
    let temp = dir.path().join("data.tmp");
    fs::write(&dest, b"old")?;
    fs::write(&temp, b"new")?;
    let holder = hold_exclusively(&dest);

    let started = Instant::now();
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        drop(holder);
    });
    publish_atomic(&temp, &dest)?;
    let waited = started.elapsed();
    release.join().unwrap();

    assert!(waited >= Duration::from_millis(80), "it cannot have succeeded before the release");
    assert_eq!(fs::read(&dest)?, b"new");
    assert!(!temp.exists());
    Ok(())
}

#[cfg(windows)]
#[test]
fn a_sharing_violation_that_never_clears_is_reported_after_the_last_attempt() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("stuck.bin");
    fs::write(&path, b"held for good")?;
    let _holder = hold_exclusively(&path);

    let policy = RetryPolicy {
        attempts: 4,
        initial: Duration::from_millis(1),
        max: Duration::from_millis(4),
    };
    let mut calls = 0;
    let err = retry_transient(&policy, || {
        calls += 1;
        fs::remove_file(&path)
    })
    .unwrap_err();

    assert_eq!(calls, 4);
    assert_eq!(err.raw_os_error(), Some(32));
    assert!(path.exists(), "the file must still be there");

    // The same through the public delete: bounded, then a typed error naming the file.
    let started = Instant::now();
    let err = remove_file_retrying(&path).unwrap_err();
    assert!(started.elapsed() >= RetryPolicy::DEFAULT.max_total_delay());
    assert!(matches!(&err, FsError::Io { op: "remove", .. }), "{err:?}");
    assert_eq!(err.io_error().and_then(io::Error::raw_os_error), Some(32));
    Ok(())
}

#[test]
fn removing_a_file_that_is_already_gone_succeeds() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("gone.bin");
    remove_file_retrying(&path)?;
    fs::write(&path, b"x")?;
    remove_file_retrying(&path)?;
    remove_file_retrying(&path)?;
    assert!(!path.exists());
    Ok(())
}

// --- user-only permissions (required test 3) ---------------------------------------------

#[test]
fn private_files_and_directories_are_user_only() -> TestResult {
    let dir = tempfile::tempdir()?;
    let nested = dir.path().join("a").join("b").join("c");
    create_private_dir_all(&nested)?;
    for created in [dir.path().join("a"), dir.path().join("a").join("b"), nested.clone()] {
        assert!(created.is_dir());
        assert!(is_private(&created)?, "{} is not user-only", created.display());
    }

    let file = nested.join("secret.bin");
    {
        use std::io::Write as _;
        let mut handle = create_private_file(&file)?;
        handle.write_all(b"secret")?;
    }
    assert!(is_private(&file)?);
    assert_eq!(fs::read(&file)?, b"secret");
    Ok(())
}

#[test]
fn create_private_file_refuses_to_reuse_an_existing_file() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exists.bin");
    fs::write(&path, b"already here")?;
    let err = create_private_file(&path).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&path)?, b"already here");
    Ok(())
}

#[test]
fn create_private_dir_all_is_idempotent_and_leaves_existing_directories_alone() -> TestResult {
    let dir = tempfile::tempdir()?;
    let existing = dir.path().join("existing");
    fs::create_dir(&existing)?;
    make_shared(&existing)?;
    assert!(!is_private(&existing)?, "control: a shared directory must not look private");

    create_private_dir_all(&existing)?;
    create_private_dir_all(&existing)?;
    assert!(!is_private(&existing)?, "an existing directory must not be modified");

    let child = existing.join("child");
    create_private_dir_all(&child)?;
    create_private_dir_all(&child)?;
    assert!(is_private(&child)?);
    Ok(())
}

#[test]
fn is_private_tells_shared_files_from_private_ones() -> TestResult {
    let dir = tempfile::tempdir()?;
    let shared = dir.path().join("shared.txt");
    fs::write(&shared, b"x")?;
    make_shared(&shared)?;
    assert!(!is_private(&shared)?);

    let err = is_private(&dir.path().join("missing")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    Ok(())
}

/// Makes `path` accessible to others, as a control for `is_private`.
#[cfg(unix)]
fn make_shared(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

/// On Windows a file created by ordinary means under the temp directory inherits entries for
/// SYSTEM and Administrators from the user profile, so it is already shared.
#[cfg(windows)]
fn make_shared(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[test]
fn create_private_dir_all_fails_when_a_file_is_in_the_way() -> TestResult {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("file");
    fs::write(&file, b"x")?;
    let err = create_private_dir_all(&file.join("below")).unwrap_err();
    assert!(matches!(err, FsError::InvalidPath { .. }), "{err:?}");
    let err = create_private_dir_all(&file).unwrap_err();
    assert!(matches!(err, FsError::InvalidPath { .. }), "{err:?}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_modes_are_0600_and_0700_whatever_the_umask() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir()?;
    let nested = dir.path().join("x").join("y");
    create_private_dir_all(&nested)?;
    for created in [dir.path().join("x"), nested.clone()] {
        assert_eq!(fs::metadata(&created)?.permissions().mode() & 0o7777, 0o700);
    }
    let file = nested.join("f");
    drop(create_private_file(&file)?);
    assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o7777, 0o600);

    let published = nested.join("published");
    write_atomic(&published, b"x")?;
    assert_eq!(fs::metadata(&published)?.permissions().mode() & 0o7777, 0o600);
    Ok(())
}

// --- long paths (spec §10.1) -------------------------------------------------------------

#[test]
fn every_operation_works_below_a_directory_deeper_than_260_characters() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut deep = dir.path().to_path_buf();
    while deep.as_os_str().len() <= 300 {
        deep.push("a-directory-name-of-forty-characters-xx");
    }
    assert!(deep.as_os_str().len() > 260);

    create_private_dir_all(&deep)?;
    assert!(is_private(&deep)?);

    let dest = deep.join("data.bin");
    write_atomic(&dest, b"first")?;
    assert_eq!(fs::read(&dest)?, b"first");
    assert!(is_private(&dest)?);

    let temp = deep.join("data.tmp");
    {
        use std::io::Write as _;
        create_private_file(&temp)?.write_all(b"second")?;
    }
    publish_atomic(&temp, &dest)?;
    assert_eq!(fs::read(&dest)?, b"second");

    remove_file_retrying(&dest)?;
    assert!(names_in(&deep).is_empty());

    let safe = long_path_safe(&dest)?;
    assert!(safe.is_absolute());
    assert!(safe.ends_with("data.bin"));
    Ok(())
}

#[test]
fn long_path_safe_makes_relative_paths_absolute_without_touching_the_disk() -> TestResult {
    let safe = long_path_safe(Path::new("does-not-exist").join("file.bin").as_path())?;
    assert!(safe.is_absolute());
    assert!(safe.ends_with(Path::new("does-not-exist").join("file.bin")));
    assert_eq!(long_path_safe(&safe)?, safe, "the conversion is idempotent");
    Ok(())
}

#[test]
fn ordinary_paths_are_not_wsl_shares() -> TestResult {
    let dir = tempfile::tempdir()?;
    assert!(!is_wsl_share(dir.path()));
    assert!(!is_wsl_share(&long_path_safe(dir.path())?));
    assert!(!is_wsl_share(Path::new("relative").join("wsl.localhost").as_path()));
    assert!(!is_wsl_share(Path::new("")));
    Ok(())
}

#[cfg(windows)]
#[test]
fn the_wsl_localhost_share_is_recognized_without_touching_it() {
    // No such distribution exists; the answer comes from the text alone.
    assert!(is_wsl_share(Path::new(r"\\wsl.localhost\NoSuchDistro\home\user")));
    assert!(is_wsl_share(Path::new(r"\\wsl$\NoSuchDistro\home\user")));
}

// --- atomic publish under crash (spec §14.1) ---------------------------------------------

const CRASH_DEST_ENV: &str = "CONSOLE_FS_CRASH_DEST";
const CRASH_PAYLOAD_LEN: usize = 64 * 1024;

/// One complete version of the crash-test file: every byte is the same value.
fn crash_payload(version: u64) -> Vec<u8> {
    vec![(version % 251) as u8; CRASH_PAYLOAD_LEN]
}

/// Not a test of its own: this is the body of the child process that
/// `a_writer_killed_mid_publish_never_leaves_a_torn_destination` starts. Run normally it
/// returns at once.
#[test]
fn helper_crash_writer() {
    let Some(dest) = std::env::var_os(CRASH_DEST_ENV) else { return };
    let dest = PathBuf::from(dest);
    // The parent kills this process. The deadline only matters if the parent itself dies.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut version = 0u64;
    while Instant::now() < deadline {
        write_atomic(&dest, &crash_payload(version)).unwrap();
        version += 1;
    }
}

#[test]
fn a_writer_killed_mid_publish_never_leaves_a_torn_destination() -> TestResult {
    const ROUNDS: usize = 10;
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("published.bin");
    let mut rng = XorShift::from_clock();
    println!("seed {}", rng.0);

    for round in 0..ROUNDS {
        let _ = fs::remove_file(&dest);
        let child = Command::new(std::env::current_exe()?)
            .args(["--exact", "helper_crash_writer", "--nocapture", "--test-threads", "1"])
            .env(CRASH_DEST_ENV, &dest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut child = KillOnDrop(child);

        // Wait for the first publish, so the kill lands while the writer is in its loop.
        let started = Instant::now();
        while !dest.exists() {
            assert!(child.0.try_wait()?.is_none(), "the writer exited by itself");
            assert!(started.elapsed() < Duration::from_secs(30), "the writer never wrote");
            thread::sleep(Duration::from_millis(2));
        }
        thread::sleep(Duration::from_micros(rng.below(40_000)));
        child.0.kill()?;
        child.0.wait()?;

        let bytes = fs::read(&dest)?;
        assert!(
            is_whole(&bytes, CRASH_PAYLOAD_LEN),
            "round {round}: torn destination of {} bytes",
            bytes.len()
        );
        // At most the one write that was in flight leaves its temporary file behind.
        let leftovers: Vec<String> =
            names_in(dir.path()).into_iter().filter(|name| name != "published.bin").collect();
        assert!(leftovers.len() <= 1, "round {round}: {leftovers:?}");
        for name in leftovers {
            assert!(name.starts_with(".tmp-"), "round {round}: unexpected file {name}");
            remove_file_retrying(&dir.path().join(name))?;
        }
    }
    Ok(())
}
