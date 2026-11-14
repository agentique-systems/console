//! Reads the registry and system directories that define a Windows login environment
//! (spec §6.6). The rules that combine them live in `regenv.rs`.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};

use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::Storage::FileSystem::GetShortPathNameW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, REG_EXPAND_SZ, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows::core::{PCWSTR, PWSTR};

use super::regenv::{self, CORE_NAMES, RegKind, RegValue, Sources, Wide, wide};
use super::{EnvBlock, EnvError, NameCase};

const MACHINE_ENVIRONMENT: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";
const USER_ENVIRONMENT: &str = "Environment";
const VOLATILE_ENVIRONMENT: &str = "Volatile Environment";
const PROFILE_LIST: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList";
const ACTIVE_COMPUTER_NAME: &str =
    r"SYSTEM\CurrentControlSet\Control\ComputerName\ActiveComputerName";
const WINDOWS_CURRENT_VERSION: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion";

/// `(registry value, variable)` pairs under [`WINDOWS_CURRENT_VERSION`], for the architecture
/// this process runs as (the same selection Windows Terminal makes).
const PROGRAM_FILES: &[(&str, &str)] = &[
    ("ProgramFilesDir", "ProgramFiles"),
    ("CommonFilesDir", "CommonProgramFiles"),
    #[cfg(target_arch = "aarch64")]
    ("ProgramFilesDir (Arm)", "ProgramFiles(Arm)"),
    #[cfg(target_arch = "aarch64")]
    ("CommonFilesDir (Arm)", "CommonProgramFiles(Arm)"),
    #[cfg(target_pointer_width = "64")]
    ("ProgramFilesDir (x86)", "ProgramFiles(x86)"),
    #[cfg(target_pointer_width = "64")]
    ("CommonFilesDir (x86)", "CommonProgramFiles(x86)"),
    #[cfg(target_pointer_width = "64")]
    ("ProgramW6432Dir", "ProgramW6432"),
    #[cfg(target_pointer_width = "64")]
    ("CommonW6432Dir", "CommonProgramW6432"),
];

/// Registry value names are at most 16,383 characters; one more for the terminator.
const MAX_VALUE_NAME: usize = 16_384;
/// Larger values cannot be environment variables (a variable is at most 32,767 characters).
const MAX_VALUE_BYTES: usize = 1 << 20;

/// Rebuilds the user's login environment from the registry as it is now (spec §6.6: "at each
/// spawn, not inherited from the daemon's own block").
pub(super) fn rebuild() -> Result<EnvBlock, EnvError> {
    let sources = read_sources()?;
    let mut block = EnvBlock::new(NameCase::Insensitive);
    for (name, value) in regenv::build(&sources, &short_path) {
        block.set(OsString::from_wide(&name), OsString::from_wide(&value));
    }
    Ok(block)
}

fn read_sources() -> Result<Sources, EnvError> {
    let failed = |key: &'static str| move |code: u32| EnvError::Registry { key, code };

    // The two keys the spec names must be readable. A missing user key is an empty one.
    let machine = Key::open(HKEY_LOCAL_MACHINE, MACHINE_ENVIRONMENT)
        .and_then(|key| key.ok_or(ERROR_FILE_NOT_FOUND.0))
        .and_then(|key| key.values())
        .map_err(failed(MACHINE_ENVIRONMENT))?;
    let user = match Key::open(HKEY_CURRENT_USER, USER_ENVIRONMENT) {
        Ok(Some(key)) => key.values(),
        Ok(None) => Ok(Vec::new()),
        Err(code) => Err(code),
    }
    .map_err(failed(USER_ENVIRONMENT))?;

    let volatile_session = current_session_id()
        .map(|session| optional_values(&format!(r"{VOLATILE_ENVIRONMENT}\{session}")))
        .unwrap_or_default();
    let profile_list = optional_key(HKEY_LOCAL_MACHINE, PROFILE_LIST);
    let profile_value = |name: &str| profile_list.as_ref().and_then(|key| key.value(name));
    let current_version = optional_key(HKEY_LOCAL_MACHINE, WINDOWS_CURRENT_VERSION);
    let program_files = PROGRAM_FILES
        .iter()
        .filter_map(|(value, variable)| {
            let directory = current_version.as_ref()?.value(value)?;
            Some((wide(variable), directory.data))
        })
        .collect();

    Ok(Sources {
        system_root: system_windows_directory(),
        program_data: profile_value("ProgramData"),
        public: profile_value("Public"),
        computer_name: optional_key(HKEY_LOCAL_MACHINE, ACTIVE_COMPUTER_NAME)
            .and_then(|key| key.value("ComputerName"))
            .map(|value| value.data),
        program_files,
        machine,
        user,
        volatile: optional_values(VOLATILE_ENVIRONMENT),
        volatile_session,
        process_core: CORE_NAMES
            .iter()
            .filter_map(|name| Some((wide(name), std::env::var_os(name)?.encode_wide().collect())))
            .collect(),
    })
}

/// Opens a key whose absence or unreadability only removes a source: the rebuild then falls
/// back as described in `regenv::Sources::process_core`.
fn optional_key(root: HKEY, path: &str) -> Option<Key> {
    match Key::open(root, path) {
        Ok(key) => key,
        Err(code) => {
            tracing::warn!(key = path, code, "registry key unreadable; continuing without it");
            None
        }
    }
}

/// The string values of an optional key under HKCU.
fn optional_values(path: &str) -> Vec<RegValue> {
    let Some(key) = optional_key(HKEY_CURRENT_USER, path) else { return Vec::new() };
    key.values().unwrap_or_else(|code| {
        tracing::warn!(key = path, code, "registry key unreadable; continuing without it");
        Vec::new()
    })
}

/// An open registry key, closed on drop.
struct Key(HKEY);

impl Key {
    /// Opens `path` under `root` for reading values. `Ok(None)`: the key does not exist.
    fn open(root: HKEY, path: &str) -> Result<Option<Key>, u32> {
        let path = nul_terminated(path);
        let mut handle = HKEY::default();
        // SAFETY: `path` is a NUL-terminated UTF-16 buffer that outlives the call and `handle`
        // is a valid out-pointer. `root` is a predefined key.
        let status = unsafe {
            RegOpenKeyExW(root, PCWSTR(path.as_ptr()), None, KEY_QUERY_VALUE, &mut handle)
        };
        match status {
            ERROR_SUCCESS => Ok(Some(Key(handle))),
            ERROR_FILE_NOT_FOUND => Ok(None),
            other => Err(other.0),
        }
    }

    /// Every `REG_SZ` and `REG_EXPAND_SZ` value of the key, in enumeration order.
    fn values(&self) -> Result<Vec<RegValue>, u32> {
        let mut values = Vec::new();
        let mut name = vec![0u16; MAX_VALUE_NAME];
        let mut data = vec![0u8; 2048];
        let mut index = 0u32;
        loop {
            let mut name_len = buffer_len(name.len());
            let mut data_len = buffer_len(data.len());
            let mut kind = 0u32;
            // SAFETY: `name` and `data` are writable buffers of the lengths passed in
            // `name_len` (UTF-16 units) and `data_len` (bytes); the other pointers refer to
            // live locals; `self.0` is an open key.
            let status = unsafe {
                RegEnumValueW(
                    self.0,
                    index,
                    Some(PWSTR(name.as_mut_ptr())),
                    &mut name_len,
                    None,
                    Some(&mut kind),
                    Some(data.as_mut_ptr()),
                    Some(&mut data_len),
                )
            };
            match status {
                ERROR_SUCCESS => {
                    let value_name = &name[..(name_len as usize).min(name.len())];
                    let bytes = &data[..(data_len as usize).min(data.len())];
                    if let Some(kind) = string_kind(REG_VALUE_TYPE(kind)) {
                        values.push(RegValue {
                            name: value_name.to_vec(),
                            kind,
                            data: decode(bytes),
                        });
                    }
                    index += 1;
                }
                // `data_len` now holds the size this value needs.
                ERROR_MORE_DATA if (data_len as usize) > data.len() => {
                    if data_len as usize > MAX_VALUE_BYTES {
                        index += 1;
                    } else {
                        data.resize(data_len as usize, 0);
                    }
                }
                ERROR_NO_MORE_ITEMS => return Ok(values),
                other => return Err(other.0),
            }
        }
    }

    /// One string value of the key. `None`: absent, unreadable, or not a string.
    fn value(&self, name: &str) -> Option<RegValue> {
        let wide_name = nul_terminated(name);
        let mut data = vec![0u8; 520];
        loop {
            let mut data_len = buffer_len(data.len());
            let mut kind = REG_VALUE_TYPE::default();
            // SAFETY: `wide_name` is NUL-terminated and outlives the call; `data` is a
            // writable buffer of `data_len` bytes; the other pointers refer to live locals;
            // `self.0` is an open key.
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    PCWSTR(wide_name.as_ptr()),
                    None,
                    Some(&mut kind),
                    Some(data.as_mut_ptr()),
                    Some(&mut data_len),
                )
            };
            match status {
                ERROR_SUCCESS => {
                    let bytes = &data[..(data_len as usize).min(data.len())];
                    return Some(RegValue {
                        name: wide(name),
                        kind: string_kind(kind)?,
                        data: decode(bytes),
                    });
                }
                ERROR_MORE_DATA
                    if (data_len as usize) > data.len() && data_len as usize <= MAX_VALUE_BYTES =>
                {
                    data.resize(data_len as usize, 0);
                }
                _ => return None,
            }
        }
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: `self.0` was opened by `RegOpenKeyExW` and is closed exactly once, here.
        let _: WIN32_ERROR = unsafe { RegCloseKey(self.0) };
    }
}

fn string_kind(kind: REG_VALUE_TYPE) -> Option<RegKind> {
    match kind {
        REG_SZ => Some(RegKind::Sz),
        REG_EXPAND_SZ => Some(RegKind::ExpandSz),
        _ => None,
    }
}

/// Registry string data (UTF-16LE bytes, usually but not always NUL-terminated) as code units
/// up to the first NUL.
fn decode(bytes: &[u8]) -> Wide {
    bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|unit| *unit != 0)
        .collect()
}

fn nul_terminated(text: &str) -> Wide {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Buffer lengths here are bounded by [`MAX_VALUE_NAME`] and [`MAX_VALUE_BYTES`].
fn buffer_len(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// The Windows directory as the system booted with it (the source of `SystemRoot`), read from
/// the system rather than from this process's environment.
fn system_windows_directory() -> Option<Wide> {
    let mut buffer = vec![0u16; 512];
    loop {
        // SAFETY: the function writes at most `buffer.len()` units into `buffer`.
        let len = unsafe { GetSystemWindowsDirectoryW(Some(&mut buffer)) } as usize;
        if len == 0 {
            return None;
        }
        if len < buffer.len() {
            buffer.truncate(len);
            return Some(buffer);
        }
        // Too small: `len` is the required size including the terminator.
        buffer.resize(len + 1, 0);
    }
}

/// The Terminal Services session this process runs in (names the per-session volatile key).
fn current_session_id() -> Option<u32> {
    let mut session = 0u32;
    // SAFETY: `session` is a valid out-pointer; the process id is this process's own.
    unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }.ok()?;
    Some(session)
}

/// The short (8.3) form of an existing path; `None` if the path does not exist or the call
/// fails, in which case the long form is kept.
fn short_path(path: &[u16]) -> Option<Wide> {
    if path.contains(&0) {
        return None;
    }
    let long: Wide = path.iter().copied().chain(std::iter::once(0)).collect();
    let mut buffer = vec![0u16; long.len().max(260)];
    loop {
        // SAFETY: `long` is NUL-terminated and outlives the call; the function writes at most
        // `buffer.len()` units into `buffer`.
        let len = unsafe { GetShortPathNameW(PCWSTR(long.as_ptr()), Some(&mut buffer)) } as usize;
        if len == 0 {
            return None;
        }
        if len < buffer.len() {
            buffer.truncate(len);
            return Some(buffer);
        }
        // Too small: `len` is the required size including the terminator.
        buffer.resize(len + 1, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_stops_at_the_first_nul_and_ignores_an_odd_byte() {
        assert_eq!(decode(&[b'A', 0, b'B', 0, 0, 0, b'C', 0]), wide("AB"));
        assert_eq!(decode(&[b'A', 0, b'B']), wide("A"));
        assert_eq!(decode(&[]), wide(""));
    }

    #[test]
    fn a_missing_key_is_not_an_error() {
        let key = Key::open(HKEY_CURRENT_USER, r"Software\Console\no-such-key-for-procenv-tests");
        assert!(matches!(key, Ok(None)));
    }

    #[test]
    fn the_windows_directory_and_session_are_known_without_the_environment() {
        let root = system_windows_directory().expect("windows directory");
        assert_eq!(root.get(1), Some(&u16::from(b':')), "{}", String::from_utf16_lossy(&root));
        assert!(current_session_id().is_some());
    }

    #[test]
    fn short_path_keeps_existing_short_paths_and_rejects_missing_ones() {
        let root = system_windows_directory().expect("windows directory");
        let short = short_path(&root).expect("the windows directory exists");
        assert_eq!(
            String::from_utf16_lossy(&short).to_ascii_uppercase(),
            String::from_utf16_lossy(&root).to_ascii_uppercase()
        );
        assert_eq!(short_path(&wide(r"C:\no\such\directory\for\procenv")), None);
        assert_eq!(short_path(&[u16::from(b'a'), 0, u16::from(b'b')]), None);
    }

    #[test]
    fn machine_key_enumeration_finds_path_as_a_string_value() {
        let key = Key::open(HKEY_LOCAL_MACHINE, MACHINE_ENVIRONMENT).expect("open");
        let values = key.expect("machine environment key exists").values().expect("enumerate");
        let path = values
            .iter()
            .find(|value| String::from_utf16_lossy(&value.name).eq_ignore_ascii_case("Path"))
            .expect("machine Path");
        assert!(!path.data.is_empty());
        assert!(!path.data.contains(&0));
    }
}
