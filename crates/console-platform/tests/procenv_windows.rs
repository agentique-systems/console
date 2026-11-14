//! Windows behaviour of `console_platform::procenv::LoginEnv` against the live registry
//! (spec §6.6: "rebuilt from the registry … at each spawn, not inherited from the daemon's own
//! block").
//!
//! The only state these tests touch outside the repository is uniquely named values
//! (`CONSOLE_TEST_<pid>_<n>_<label>`) under HKCU `Environment`, removed by a guard that also
//! runs when a test panics. `WM_SETTINGCHANGE` is never broadcast.
#![cfg(windows)]

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use console_platform::procenv::{EnvBlock, LoginEnv, LoginEnvOptions, NameCase};
use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE};
use windows::Win32::Security::{TOKEN_DUPLICATE, TOKEN_QUERY};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_EXPAND_SZ,
    REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::PCWSTR;

const MACHINE_ENVIRONMENT: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";
const USER_ENVIRONMENT: &str = "Environment";
/// Every value these tests create starts with this.
const TEST_PREFIX: &str = "CONSOLE_TEST_";

/// `cargo test` runs the tests of this file on several threads of one process. Tests that
/// change the process environment take this lock for writing; everything that reads it
/// (including `LoginEnv::current`) takes it for reading.
static PROCESS_ENV: RwLock<()> = RwLock::new(());

fn read_env() -> std::sync::RwLockReadGuard<'static, ()> {
    PROCESS_ENV.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_env() -> std::sync::RwLockWriteGuard<'static, ()> {
    PROCESS_ENV.write().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn current() -> EnvBlock {
    LoginEnv::new(LoginEnvOptions::default()).current().expect("rebuild the login environment")
}

fn text(value: Option<&OsStr>) -> Option<String> {
    value.map(|value| value.to_string_lossy().into_owned())
}

fn nul_terminated(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// An open registry key, closed on drop.
struct Key(HKEY);

impl Key {
    fn open(root: HKEY, path: &str, write: bool) -> Key {
        let path_z = nul_terminated(path);
        let access = if write { KEY_QUERY_VALUE | KEY_SET_VALUE } else { KEY_QUERY_VALUE };
        let mut handle = HKEY::default();
        // SAFETY: `path_z` is NUL-terminated and outlives the call; `handle` is a valid
        // out-pointer.
        let status =
            unsafe { RegOpenKeyExW(root, PCWSTR(path_z.as_ptr()), None, access, &mut handle) };
        assert_eq!(status, ERROR_SUCCESS, "open {path}");
        Key(handle)
    }

    /// A string value and its type; `None` if it does not exist.
    fn string(&self, name: &str) -> Option<(REG_VALUE_TYPE, String)> {
        let name_z = nul_terminated(name);
        let mut kind = REG_VALUE_TYPE::default();
        let mut bytes = vec![0u8; 1 << 17];
        let mut len = u32::try_from(bytes.len()).unwrap();
        // SAFETY: `name_z` is NUL-terminated; `bytes` is writable for `len` bytes; the other
        // pointers refer to live locals.
        let status = unsafe {
            RegQueryValueExW(
                self.0,
                PCWSTR(name_z.as_ptr()),
                None,
                Some(&mut kind),
                Some(bytes.as_mut_ptr()),
                Some(&mut len),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return None;
        }
        assert_eq!(status, ERROR_SUCCESS, "query {name}");
        let units: Vec<u16> = bytes[..len as usize]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|unit| *unit != 0)
            .collect();
        Some((kind, String::from_utf16_lossy(&units)))
    }

    fn set(&self, name: &str, kind: REG_VALUE_TYPE, data: &str) {
        let name_z = nul_terminated(name);
        let bytes: Vec<u8> =
            nul_terminated(data).iter().flat_map(|unit| unit.to_le_bytes()).collect();
        // SAFETY: `name_z` is NUL-terminated and `bytes` is a live slice.
        let status =
            unsafe { RegSetValueExW(self.0, PCWSTR(name_z.as_ptr()), None, kind, Some(&bytes)) };
        assert_eq!(status, ERROR_SUCCESS, "set {name}");
    }

    /// Deletes a value; `true` if it existed.
    fn delete(&self, name: &str) -> bool {
        let name_z = nul_terminated(name);
        // SAFETY: `name_z` is NUL-terminated and outlives the call.
        let status = unsafe { RegDeleteValueW(self.0, PCWSTR(name_z.as_ptr())) };
        assert!(
            status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND,
            "delete {name}: {status:?}"
        );
        status == ERROR_SUCCESS
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by `RegOpenKeyExW` and is closed once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

/// A uniquely named value under HKCU `Environment` that is deleted when the guard drops —
/// also during a panic. Nothing is broadcast: the rebuild must see it without any notification.
struct UserValue {
    name: String,
}

impl UserValue {
    fn create(label: &str, kind: REG_VALUE_TYPE, data: &str) -> UserValue {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let value = UserValue { name: format!("{TEST_PREFIX}{}_{n}_{label}", std::process::id()) };
        value.set(kind, data);
        value
    }

    fn set(&self, kind: REG_VALUE_TYPE, data: &str) {
        Key::open(HKEY_CURRENT_USER, USER_ENVIRONMENT, true).set(&self.name, kind, data);
    }

    fn exists(name: &str) -> bool {
        Key::open(HKEY_CURRENT_USER, USER_ENVIRONMENT, false).string(name).is_some()
    }

    /// Deletes the value now and proves that it is gone.
    fn remove(self) {
        let name = self.name.clone();
        drop(self);
        assert!(!UserValue::exists(&name), "{name} must be gone from HKCU\\Environment");
    }
}

impl Drop for UserValue {
    fn drop(&mut self) {
        Key::open(HKEY_CURRENT_USER, USER_ENVIRONMENT, true).delete(&self.name);
    }
}

/// What `CreateEnvironmentBlock(token, FALSE)` returns for this process's user: the records in
/// block order.
fn create_environment_block() -> Vec<(String, String)> {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo-handle of the current process is always valid; `token` is a valid
    // out-pointer.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_DUPLICATE, &mut token) }
        .expect("open the process token");
    let mut block: *mut c_void = std::ptr::null_mut();
    // SAFETY: `block` is a valid out-pointer and `token` an open primary token with the access
    // the function documents.
    let created = unsafe { CreateEnvironmentBlock(&mut block, Some(token), false) };
    // SAFETY: `token` was opened above and is closed once.
    unsafe { CloseHandle(token) }.expect("close the token");
    created.expect("CreateEnvironmentBlock");

    let mut records = Vec::new();
    let mut cursor = block.cast::<u16>().cast_const();
    loop {
        let mut record = Vec::new();
        // SAFETY: the block is a sequence of NUL-terminated UTF-16 strings closed by an empty
        // string; the cursor never moves past that final terminator.
        unsafe {
            while *cursor != 0 {
                record.push(*cursor);
                cursor = cursor.add(1);
            }
            cursor = cursor.add(1);
        }
        if record.is_empty() {
            break;
        }
        records.push(split_record(&String::from_utf16_lossy(&record)));
    }
    // SAFETY: `block` came from `CreateEnvironmentBlock` and is destroyed once.
    unsafe { DestroyEnvironmentBlock(block) }.expect("destroy the block");
    records
}

/// Splits `NAME=value`. A name may start with `=` (`=C:`), so the separator is searched after
/// the first character.
fn split_record(record: &str) -> (String, String) {
    let (equals, _) = record.char_indices().skip(1).find(|(_, ch)| *ch == '=').expect("NAME=value");
    (record[..equals].to_owned(), record[equals + 1..].to_owned())
}

/// The variables of a block without the values tests create: tests in other processes add and
/// remove theirs at any time.
fn without_test_values(block: &EnvBlock) -> Vec<(String, String)> {
    block
        .iter()
        .map(|(name, value)| {
            (name.to_string_lossy().into_owned(), value.to_string_lossy().into_owned())
        })
        .filter(|(name, _)| !is_test_value(name))
        .collect()
}

fn is_test_value(name: &str) -> bool {
    name.to_ascii_uppercase().starts_with(TEST_PREFIX)
}

/// The records of our own block, as `CreateProcessW` would receive them.
fn windows_block_records(block: &EnvBlock) -> Vec<(String, String)> {
    let wide = block.to_windows_block();
    assert_eq!(&wide[wide.len() - 2..], &[0, 0]);
    wide[..wide.len() - 2]
        .split(|unit| *unit == 0)
        .map(|record| split_record(&String::from_utf16_lossy(record)))
        .collect()
}

// --- required test 4 -------------------------------------------------------------------------

#[test]
fn a_value_added_to_the_user_environment_key_is_visible_to_the_next_call() {
    let _env = read_env();
    let login = LoginEnv::new(LoginEnvOptions::default());
    let before = login.current().expect("rebuild");

    let value = UserValue::create("live", REG_SZ, "first");
    assert_eq!(before.get(&value.name), None);
    // Same `LoginEnv`, no restart, no WM_SETTINGCHANGE: the block is rebuilt at every call.
    let seen = login.current().expect("rebuild");
    assert_eq!(text(seen.get(&value.name)).as_deref(), Some("first"));
    assert_eq!(seen.case(), NameCase::Insensitive);
    assert_eq!(seen.get(&value.name.to_lowercase()), seen.get(&value.name));

    value.set(REG_SZ, "second");
    assert_eq!(text(login.current().expect("rebuild").get(&value.name)).as_deref(), Some("second"));

    let name = value.name.clone();
    value.remove();
    assert_eq!(login.current().expect("rebuild").get(&name), None, "and it disappears again");
    assert!(!UserValue::exists(&name));
}

#[test]
fn the_guard_removes_its_value_when_a_test_panics() {
    let name = std::sync::Mutex::new(String::new());
    let outcome = std::panic::catch_unwind(|| {
        let value = UserValue::create("panic", REG_SZ, "x");
        name.lock().unwrap().clone_from(&value.name);
        assert!(UserValue::exists(&value.name));
        panic!("simulated test failure");
    });
    assert!(outcome.is_err());
    let name = name.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    assert!(name.starts_with(TEST_PREFIX));
    assert!(!UserValue::exists(&name), "{name} must be gone after the panic");
}

// --- required test 5 -------------------------------------------------------------------------

#[test]
fn path_holds_the_machine_entries_first_and_then_the_user_entries() {
    let _env = read_env();
    let entries = |path: &str| -> Vec<String> {
        path.split(';').filter(|entry| !entry.is_empty()).map(str::to_owned).collect()
    };
    let machine = Key::open(HKEY_LOCAL_MACHINE, MACHINE_ENVIRONMENT, false)
        .string("Path")
        .map(|(_, path)| entries(&path))
        .expect("the machine has a Path");
    let user = Key::open(HKEY_CURRENT_USER, USER_ENVIRONMENT, false)
        .string("Path")
        .map(|(_, path)| entries(&path))
        .unwrap_or_default();
    if user.is_empty() {
        eprintln!("NOTE: this user has no Path of their own; only the machine part is checked");
    }

    let block = current();
    let path = text(block.get("PATH")).expect("PATH");
    let system_root = text(block.get("SystemRoot")).expect("SystemRoot");
    let merged = entries(&path);
    assert_eq!(merged.len(), machine.len() + user.len(), "machine + user entries: {path}");
    assert!(!path.ends_with(';'));

    let expected = |raw: &str| -> Option<String> {
        const ROOT: &str = "%systemroot%";
        let rooted = raw.get(..ROOT.len()).is_some_and(|start| start.eq_ignore_ascii_case(ROOT));
        if rooted && !raw[ROOT.len()..].contains('%') {
            Some(format!("{system_root}{}", &raw[ROOT.len()..]))
        } else if raw.contains('%') {
            None // other references are covered by the comparison with CreateEnvironmentBlock
        } else {
            Some(raw.to_owned())
        }
    };
    let mut checked = 0;
    for (index, raw) in machine.iter().chain(user.iter()).enumerate() {
        if let Some(expected) = expected(raw) {
            assert_eq!(merged[index], expected, "entry {index} of {path}");
            checked += 1;
        }
    }
    assert!(checked >= machine.len().min(3), "only {checked} entries could be checked");
}

#[test]
fn reg_expand_sz_values_come_back_expanded_and_reg_sz_values_literal() {
    let _env = read_env();
    let expanded = UserValue::create("expand", REG_EXPAND_SZ, r"%USERPROFILE%\x");
    let literal = UserValue::create("literal", REG_SZ, r"%USERPROFILE%\x");
    let unknown =
        UserValue::create("unknown", REG_EXPAND_SZ, r"a;%CONSOLE_TEST_NO_SUCH%;%SystemRoot%;50%");
    // Longer than any buffer the reader starts with.
    let long_data = format!(r"%SystemDrive%\{}", "long-segment;".repeat(600));
    let long = UserValue::create("long", REG_EXPAND_SZ, &long_data);

    let block = current();
    let profile = std::env::var("USERPROFILE").expect("USERPROFILE of the test process");
    let root = std::env::var("SystemRoot").expect("SystemRoot of the test process");
    let drive = std::env::var("SystemDrive").expect("SystemDrive of the test process");
    assert_eq!(text(block.get(&expanded.name)), Some(format!(r"{profile}\x")));
    assert_eq!(text(block.get(&literal.name)).as_deref(), Some(r"%USERPROFILE%\x"));
    assert_eq!(
        text(block.get(&unknown.name)),
        Some(format!("a;%CONSOLE_TEST_NO_SUCH%;{root};50%")),
        "unknown references and lone percent signs stay as written"
    );
    assert_eq!(
        text(block.get(&long.name)),
        Some(format!(r"{drive}\{}", "long-segment;".repeat(600)))
    );

    for value in [expanded, literal, unknown, long] {
        value.remove();
    }
}

/// Puts the process environment back as it was, even if the test panics.
struct RestoreEnv(Vec<(&'static str, Option<OsString>)>);

impl Drop for RestoreEnv {
    fn drop(&mut self) {
        for (name, value) in &self.0 {
            // SAFETY: the caller holds the `PROCESS_ENV` write lock, so no other thread of this
            // test binary reads or writes the environment.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

#[test]
fn core_variables_are_present_even_when_the_calling_process_has_removed_them() {
    let _env = write_env();
    let reference = current();
    const REMOVED: &[&str] = &[
        "SystemRoot",
        "SystemDrive",
        "windir",
        "USERPROFILE",
        "TEMP",
        "TMP",
        "USERNAME",
        "USERDOMAIN",
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramData",
        "ALLUSERSPROFILE",
        "PUBLIC",
        "ProgramFiles",
        "COMPUTERNAME",
        "HOMEDRIVE",
        "HOMEPATH",
        "PATH",
        "PATHEXT",
        "ComSpec",
    ];
    let restore = RestoreEnv(REMOVED.iter().map(|name| (*name, std::env::var_os(name))).collect());
    for name in REMOVED {
        // SAFETY: this test holds the `PROCESS_ENV` write lock, so no other thread of this
        // test binary reads or writes the environment.
        unsafe { std::env::remove_var(name) };
    }
    assert!(std::env::var_os("SystemRoot").is_none() && std::env::var_os("USERNAME").is_none());

    let stripped = current();
    drop(restore);

    for name in ["SystemRoot", "USERPROFILE", "TEMP", "USERNAME"] {
        let value = text(stripped.get(name)).unwrap_or_else(|| panic!("{name} is missing"));
        assert!(!value.is_empty() && !value.contains('%'), "{name}={value}");
    }
    assert_ne!(text(stripped.get("USERNAME")).as_deref(), Some("SYSTEM"));
    assert_eq!(
        without_test_values(&stripped),
        without_test_values(&reference),
        "nothing in the block depends on the caller's environment"
    );
    for name in REMOVED {
        assert!(stripped.get(name).is_some(), "{name} is missing");
    }
    let path = text(stripped.get("PATH")).expect("PATH").to_ascii_lowercase();
    let root = text(stripped.get("SystemRoot")).expect("SystemRoot").to_ascii_lowercase();
    assert!(path.contains(&format!(r"{root}\system32")), "%SystemRoot% was expanded: {path}");
}

/// The daemon may have been started with a doctored environment (a wrapper, a test harness, a
/// stale session). Where it disagrees with the registry, the registry wins.
#[test]
fn the_registry_wins_where_the_calling_process_disagrees() {
    let _env = write_env();
    let reference = current();
    const DOCTORED: &[(&str, &str)] = &[
        ("USERPROFILE", r"C:\Users\somebody-else"),
        ("USERNAME", "somebody-else"),
        ("USERDOMAIN", "ELSEWHERE"),
        ("APPDATA", r"C:\Users\somebody-else\AppData\Roaming"),
        ("LOCALAPPDATA", r"C:\Users\somebody-else\AppData\Local"),
        ("HOMEDRIVE", "Z:"),
        ("HOMEPATH", r"\elsewhere"),
        ("SystemRoot", r"Z:\NOT-WINDOWS"),
        ("SystemDrive", "Z:"),
        ("ProgramData", r"Z:\ProgramData"),
        ("COMPUTERNAME", "OTHERBOX"),
        ("TEMP", r"Z:\temp"),
        ("PATH", r"Z:\only\this"),
    ];
    let restore =
        RestoreEnv(DOCTORED.iter().map(|(name, _)| (*name, std::env::var_os(name))).collect());
    for (name, value) in DOCTORED {
        // SAFETY: this test holds the `PROCESS_ENV` write lock, so no other thread of this
        // test binary reads or writes the environment.
        unsafe { std::env::set_var(name, value) };
    }
    assert_eq!(std::env::var("USERNAME").as_deref(), Ok("somebody-else"));

    let expanded = UserValue::create("disagree", REG_EXPAND_SZ, r"%USERPROFILE%|%SystemRoot%");
    let doctored = current();
    drop(restore);

    for (name, value) in DOCTORED {
        assert_ne!(
            text(doctored.get(name)).as_deref(),
            Some(*value),
            "{name} came from the process"
        );
        assert_eq!(doctored.get(name), reference.get(name), "{name}");
    }
    let profile = text(reference.get("USERPROFILE")).expect("USERPROFILE");
    let root = text(reference.get("SystemRoot")).expect("SystemRoot");
    assert_eq!(text(doctored.get(&expanded.name)), Some(format!("{profile}|{root}")));
    expanded.remove();
}

// --- required test 6 -------------------------------------------------------------------------

#[test]
fn a_variable_that_exists_only_in_the_calling_process_is_not_in_the_block() {
    let _env = write_env();
    let name = format!("CONSOLE_PROC_ONLY_{}", std::process::id());
    // SAFETY: this test holds the `PROCESS_ENV` write lock, so no other thread of this test
    // binary reads or writes the environment.
    unsafe { std::env::set_var(&name, "inherited") };
    let inherited = EnvBlock::from_process();
    let rebuilt = current();
    // SAFETY: as above.
    unsafe { std::env::remove_var(&name) };

    assert_eq!(text(inherited.get(&name)).as_deref(), Some("inherited"));
    assert_eq!(rebuilt.get(&name), None, "the block is rebuilt, not inherited");

    // The same holds for everything else the process merely inherited: every variable of the
    // block is one the system defines for this user.
    let system: BTreeMap<String, String> = create_environment_block()
        .into_iter()
        .map(|(name, value)| (name.to_ascii_uppercase(), value))
        .collect();
    for (name, _) in rebuilt.iter() {
        let name = name.to_string_lossy();
        assert!(
            system.contains_key(&name.to_ascii_uppercase()) || is_test_value(&name),
            "{name} is not part of the login environment"
        );
    }
}

// --- required test 9: CreateEnvironmentBlock as the oracle ------------------------------------

#[test]
fn create_environment_block_rereads_the_registry_on_every_call() {
    let _env = read_env();
    let value = UserValue::create("oracle", REG_SZ, "one");
    let find = |records: Vec<(String, String)>| {
        records.into_iter().find(|(name, _)| name.eq_ignore_ascii_case(&value.name)).map(|(_, v)| v)
    };
    assert_eq!(find(create_environment_block()).as_deref(), Some("one"));
    value.set(REG_SZ, "two");
    assert_eq!(find(create_environment_block()).as_deref(), Some("two"));
    let name = value.name.clone();
    value.remove();
    assert!(create_environment_block().iter().all(|(n, _)| !n.eq_ignore_ascii_case(&name)));
}

#[test]
fn the_rebuilt_block_equals_create_environment_block() {
    let _env = read_env();
    // Other tests (in other processes) add and remove their own values meanwhile: leave every
    // test value out of the comparison.
    let keep = |records: Vec<(String, String)>| -> Vec<(String, String)> {
        records.into_iter().filter(|(name, _)| !is_test_value(name)).collect()
    };
    let system = keep(create_environment_block());
    let ours = keep(windows_block_records(&current()));
    assert!(system.len() > 20, "{system:?}");

    let system_map: BTreeMap<&str, &str> =
        system.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
    let ours_map: BTreeMap<&str, &str> =
        ours.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
    let missing: Vec<_> =
        system_map.iter().filter(|(name, _)| !ours_map.contains_key(*name)).collect();
    let extra: Vec<_> =
        ours_map.iter().filter(|(name, _)| !system_map.contains_key(*name)).collect();
    let different: Vec<_> = system_map
        .iter()
        .filter_map(|(name, value)| {
            let our_value = ours_map.get(name)?;
            (our_value != value).then_some((name, value, our_value))
        })
        .collect();
    assert!(
        missing.is_empty() && extra.is_empty() && different.is_empty(),
        "missing from ours: {missing:?}\nonly in ours: {extra:?}\n(name, system, ours): {different:?}"
    );
    assert_eq!(ours, system, "same records in the same (case-insensitively sorted) order");
}

// --- measurement -----------------------------------------------------------------------------

#[test]
fn one_rebuild_takes_about_a_millisecond() {
    let _env = read_env();
    let login = LoginEnv::new(LoginEnvOptions::default());
    let measure = |call: &dyn Fn()| -> Duration {
        let mut samples: Vec<Duration> = (0..100)
            .map(|_| {
                let started = Instant::now();
                call();
                started.elapsed()
            })
            .collect();
        samples.sort();
        (samples[49] + samples[50]) / 2
    };
    let ours = measure(&|| {
        login.current().expect("rebuild");
    });
    let system = measure(&|| {
        create_environment_block();
    });
    let variables = login.current().expect("rebuild").len();
    println!(
        "MEASURED: LoginEnv::current() median of 100 = {ours:?} ({variables} variables); \
         CreateEnvironmentBlock median of 100 = {system:?}"
    );
    // A spawn must not notice the rebuild. The bound is far above the measurement so that a
    // busy machine does not fail the test.
    assert!(ours < Duration::from_millis(100), "median {ours:?}");
}

#[test]
fn rebuilt_values_survive_the_round_trip_to_a_windows_block() {
    let _env = read_env();
    let value = UserValue::create("unicode", REG_SZ, "smile 😀 / ünïcode");
    let block = current();
    let wide: Vec<u16> = block.get(&value.name).expect("test value").encode_wide().collect();
    assert_eq!(OsString::from_wide(&wide), OsString::from("smile 😀 / ünïcode"));
    let records = windows_block_records(&block);
    assert!(records.contains(&(value.name.clone(), "smile 😀 / ünïcode".to_owned())));
    assert_eq!(records.len(), block.len(), "every rebuilt variable fits a Windows block");
    value.remove();
}
