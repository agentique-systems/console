//! The real [`SystemView`] on Windows: the process environment, the filesystem, file version
//! resources, and the registry. Read-only, and no process is started.

use std::ffi::c_void;
use std::os::windows::fs::MetadataExt;

use windows::Win32::Foundation::{
    ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_ENUMERATE_SUB_KEYS, REG_DWORD, REG_EXPAND_SZ,
    REG_SZ, REG_VALUE_TYPE, RRF_NOEXPAND, RRF_RT_ANY, RegCloseKey, RegEnumKeyExW, RegGetValueW,
    RegOpenKeyExW,
};
use windows::core::{PCWSTR, PWSTR, w};

use super::{RegHive, RegValue, SystemView};

/// `FILE_ATTRIBUTE_REPARSE_POINT`: app execution aliases are reparse points that cannot be
/// opened like files.
const REPARSE_POINT: u32 = 0x400;
/// `VS_FIXEDFILEINFO::dwSignature`.
const FIXED_FILE_INFO_SIGNATURE: u32 = 0xFEEF_04BD;
/// Registry key names are at most 255 characters; one more for the terminator.
const MAX_KEY_NAME: usize = 256;
/// Bounds on what is read: nothing detection needs is larger.
const MAX_SUBKEYS: u32 = 4096;
const MAX_VALUE_BYTES: u32 = 64 * 1024;
const MAX_VERSION_INFO_BYTES: u32 = 1024 * 1024;
const MAX_DIR_ENTRIES: usize = 1024;

/// The machine this process runs on.
pub(super) struct HostSystem;

impl SystemView for HostSystem {
    fn env(&self, name: &str) -> Option<String> {
        // A name with `=` or NUL cannot be a variable (and would make `var_os` panic).
        if name.is_empty() || name.contains(['=', '\0']) {
            return None;
        }
        std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
    }

    fn file_exists(&self, path: &str) -> bool {
        match std::fs::metadata(path) {
            Ok(metadata) => metadata.is_file(),
            // An app execution alias (`%LOCALAPPDATA%\Microsoft\WindowsApps\pwsh.exe`) cannot
            // be followed, but it can be started: accept a reparse point that is not a
            // directory.
            Err(_) => std::fs::symlink_metadata(path).is_ok_and(|metadata| {
                !metadata.is_dir() && metadata.file_attributes() & REPARSE_POINT != 0
            }),
        }
    }

    fn dir_entries(&self, path: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(path) else { return Vec::new() };
        entries
            .filter_map(Result::ok)
            .take(MAX_DIR_ENTRIES)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect()
    }

    fn file_version(&self, path: &str) -> Option<String> {
        let wide_path = nul_terminated(path)?;
        // SAFETY: `wide_path` is a NUL-terminated UTF-16 string that outlives the call.
        let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(wide_path.as_ptr()), None) };
        if size == 0 || size > MAX_VERSION_INFO_BYTES {
            return None;
        }
        let mut block = vec![0u8; size as usize];
        // SAFETY: `block` is a writable buffer of `size` bytes; `wide_path` as above.
        unsafe {
            GetFileVersionInfoW(PCWSTR(wide_path.as_ptr()), None, size, block.as_mut_ptr().cast())
        }
        .ok()?;

        let mut info: *mut c_void = std::ptr::null_mut();
        let mut info_len = 0u32;
        // SAFETY: `block` holds the version resource filled in above and stays alive while
        // `info`, which points into it, is used; the out-pointers refer to live locals.
        let found =
            unsafe { VerQueryValueW(block.as_ptr().cast(), w!("\\"), &mut info, &mut info_len) };
        if !found.as_bool() || info.is_null() || (info_len as usize) < size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        // SAFETY: `info` points to at least `size_of::<VS_FIXEDFILEINFO>()` readable bytes
        // inside `block` (checked above). The read is unaligned because `block` is a byte
        // buffer; the type is plain integers, so every bit pattern is valid.
        let fixed = unsafe { info.cast::<VS_FIXEDFILEINFO>().read_unaligned() };
        if fixed.dwSignature != FIXED_FILE_INFO_SIGNATURE {
            return None;
        }
        let (high, low) = (fixed.dwProductVersionMS, fixed.dwProductVersionLS);
        let parts = [high >> 16, high & 0xFFFF, low >> 16, low & 0xFFFF];
        if parts == [0; 4] {
            return None;
        }
        // `7.5.13.0` reads as `7.5.13`; a non-zero fourth part is kept (`2.42.0.2`).
        let shown = if parts[3] == 0 { &parts[..3] } else { &parts[..] };
        Some(shown.iter().map(u32::to_string).collect::<Vec<_>>().join("."))
    }

    fn registry_value(&self, hive: RegHive, key: &str, name: &str) -> Option<RegValue> {
        let wide_key = nul_terminated(key)?;
        let wide_name = nul_terminated(name)?;
        // `u32` storage keeps the buffer aligned for UTF-16 and DWORD data.
        let mut data = vec![0u32; 130];
        loop {
            let mut kind = REG_VALUE_TYPE::default();
            let mut byte_len = u32::try_from(data.len() * 4).unwrap_or(MAX_VALUE_BYTES);
            // SAFETY: both names are NUL-terminated UTF-16 strings that outlive the call;
            // `data` is a writable buffer of `byte_len` bytes; the other pointers refer to
            // live locals. `RRF_NOEXPAND` keeps `REG_EXPAND_SZ` data as stored.
            let status = unsafe {
                RegGetValueW(
                    root(hive),
                    PCWSTR(wide_key.as_ptr()),
                    PCWSTR(wide_name.as_ptr()),
                    RRF_RT_ANY | RRF_NOEXPAND,
                    Some(&mut kind),
                    Some(data.as_mut_ptr().cast()),
                    Some(&mut byte_len),
                )
            };
            match status {
                ERROR_SUCCESS => return Some(decode_value(kind, &data, byte_len as usize)),
                // `byte_len` now holds the size the value needs.
                ERROR_MORE_DATA if byte_len as usize > data.len() * 4 => {
                    if byte_len > MAX_VALUE_BYTES {
                        return Some(RegValue::Other);
                    }
                    data.resize((byte_len as usize).div_ceil(4), 0);
                }
                // The key or the value does not exist, or it cannot be read.
                _ => return None,
            }
        }
    }

    fn registry_subkeys(&self, hive: RegHive, key: &str) -> Option<Vec<String>> {
        let wide_key = nul_terminated(key)?;
        let mut handle = HKEY::default();
        // SAFETY: `wide_key` is a NUL-terminated UTF-16 string that outlives the call and
        // `handle` is a valid out-pointer. `root(hive)` is a predefined key.
        let status = unsafe {
            RegOpenKeyExW(
                root(hive),
                PCWSTR(wide_key.as_ptr()),
                None,
                KEY_ENUMERATE_SUB_KEYS,
                &mut handle,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let key = OpenKey(handle);

        let mut names = Vec::new();
        let mut name = [0u16; MAX_KEY_NAME];
        for index in 0..MAX_SUBKEYS {
            let mut name_len = MAX_KEY_NAME as u32;
            // SAFETY: `name` is a writable buffer of `name_len` UTF-16 units; `name_len` is a
            // live local; `key.0` is an open key with enumerate access.
            let status = unsafe {
                RegEnumKeyExW(
                    key.0,
                    index,
                    Some(PWSTR(name.as_mut_ptr())),
                    &mut name_len,
                    None,
                    None,
                    None,
                    None,
                )
            };
            match status {
                ERROR_SUCCESS => {
                    let units = &name[..(name_len as usize).min(name.len())];
                    names.push(String::from_utf16_lossy(units));
                }
                ERROR_NO_MORE_ITEMS => break,
                // A key that changes while it is read: return what was seen.
                _ => break,
            }
        }
        Some(names)
    }

    fn passwd_shell(&self) -> Option<String> {
        None
    }

    fn etc_shells(&self) -> Option<String> {
        None
    }
}

fn root(hive: RegHive) -> HKEY {
    match hive {
        RegHive::CurrentUser => HKEY_CURRENT_USER,
        RegHive::LocalMachine => HKEY_LOCAL_MACHINE,
    }
}

/// `text` as a NUL-terminated UTF-16 string. `None`: it contains a NUL, so it cannot name a
/// file, key, or value.
fn nul_terminated(text: &str) -> Option<Vec<u16>> {
    if text.contains('\0') {
        return None;
    }
    Some(text.encode_utf16().chain(std::iter::once(0)).collect())
}

/// Decodes the first `byte_len` bytes of `data` as a value of type `kind`.
fn decode_value(kind: REG_VALUE_TYPE, data: &[u32], byte_len: usize) -> RegValue {
    match kind {
        REG_SZ | REG_EXPAND_SZ => {
            let units: Vec<u16> = data
                .iter()
                .flat_map(|word| [*word as u16, (*word >> 16) as u16])
                .take(byte_len / 2)
                .take_while(|unit| *unit != 0)
                .collect();
            RegValue::String(String::from_utf16_lossy(&units))
        }
        REG_DWORD if byte_len == 4 => data.first().map_or(RegValue::Other, |v| RegValue::Dword(*v)),
        _ => RegValue::Other,
    }
}

/// An open registry key, closed on drop.
struct OpenKey(HKEY);

impl Drop for OpenKey {
    fn drop(&mut self) {
        // SAFETY: `self.0` was opened by `RegOpenKeyExW` and is closed exactly once, here.
        let _: WIN32_ERROR = unsafe { RegCloseKey(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_stop_at_the_first_nul_and_respect_the_length() {
        // "Ab\0" as little-endian UTF-16 packed into u32 words: 'A','b' | 0,'x'.
        let data = [u32::from(b'A') | (u32::from(b'b') << 16), u32::from(b'x') << 16];
        assert_eq!(decode_value(REG_SZ, &data, 8), RegValue::String("Ab".to_owned()));
        assert_eq!(decode_value(REG_EXPAND_SZ, &data, 2), RegValue::String("A".to_owned()));
        assert_eq!(decode_value(REG_SZ, &data, 0), RegValue::String(String::new()));
    }

    #[test]
    fn dwords_need_exactly_four_bytes() {
        assert_eq!(decode_value(REG_DWORD, &[2], 4), RegValue::Dword(2));
        assert_eq!(decode_value(REG_DWORD, &[2, 0], 8), RegValue::Other);
        assert_eq!(decode_value(REG_VALUE_TYPE(3), &[2], 4), RegValue::Other);
    }

    #[test]
    fn names_with_nul_are_rejected_before_any_call() {
        assert_eq!(nul_terminated("a\0b"), None);
        assert_eq!(nul_terminated("ab"), Some(vec![97, 98, 0]));
        let system = HostSystem;
        assert_eq!(system.registry_value(RegHive::CurrentUser, "a\0b", "x"), None);
        assert_eq!(system.registry_subkeys(RegHive::CurrentUser, "a\0b"), None);
        assert_eq!(system.file_version("a\0b"), None);
        assert_eq!(system.env("a=b"), None);
        assert_eq!(system.env(""), None);
    }
}
