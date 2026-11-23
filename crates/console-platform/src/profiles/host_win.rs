//! The real system on Windows, behind [`super::HostSystem`]: the filesystem, drive types, file
//! version resources, and the registry, read-only; and `wsl.exe --list --verbose`, the one
//! process detection starts ([`wsl_list`]).

use std::ffi::{OsString, c_void};
use std::io::Read;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use windows::Win32::System::SystemInformation::GetSystemDirectoryW;

use windows::Win32::Foundation::{
    ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, HANDLE, WIN32_ERROR,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FileAttributeTagInfo, GetDriveTypeW,
    GetFileInformationByHandleEx, GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO,
    VerQueryValueW,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_ENUMERATE_SUB_KEYS, REG_DWORD, REG_EXPAND_SZ,
    REG_SZ, REG_VALUE_TYPE, RRF_NOEXPAND, RRF_RT_ANY, RegCloseKey, RegEnumKeyExW, RegGetValueW,
    RegOpenKeyExW,
};
use windows::core::{PCWSTR, PWSTR, w};

use super::{MAX_WSL_LIST_BYTES, RegHive, RegValue, WslListing};

/// `FILE_ATTRIBUTE_DIRECTORY` and `FILE_ATTRIBUTE_REPARSE_POINT`.
const DIRECTORY: u32 = 0x10;
const REPARSE_POINT: u32 = 0x400;
/// `IO_REPARSE_TAG_APPEXECLINK`: the reparse tag of an app execution alias.
const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000_001B;
/// `GetDriveTypeW` results for volumes that answer without a server or a device to wait for.
const DRIVE_FIXED: u32 = 3;
const DRIVE_RAMDISK: u32 = 6;
/// `VS_FIXEDFILEINFO::dwSignature`.
const FIXED_FILE_INFO_SIGNATURE: u32 = 0xFEEF_04BD;
/// Registry key names are at most 255 characters; one more for the terminator.
const MAX_KEY_NAME: usize = 256;
/// Bounds on what is read: nothing detection needs is larger.
const MAX_SUBKEYS: u32 = 4096;
const MAX_VALUE_BYTES: u32 = 64 * 1024;
const MAX_VERSION_INFO_BYTES: u32 = 1024 * 1024;
const MAX_DIR_ENTRIES: usize = 1024;

pub(super) fn file_exists(path: &str) -> bool {
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.is_file(),
        // `metadata` follows links, so this is a missing file, a dangling link, or a reparse
        // point that cannot be followed. Of those only an app execution alias can be started.
        Err(_) => is_app_execution_alias(path),
    }
}

/// True for an app execution alias such as `%LOCALAPPDATA%\Microsoft\WindowsApps\pwsh.exe`: a
/// reparse point with the alias tag, which the Store creates for an installed package.
/// Symbolic links and junctions, dangling or not, have other tags and are not accepted here.
fn is_app_execution_alias(path: &str) -> bool {
    // No access rights are needed to query attributes, and the reparse point itself is opened
    // instead of its target.
    let opened = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path);
    let Ok(file) = opened else { return false };
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: `file` is an open handle for the duration of the call, and `info` is writable
    // storage of exactly the size passed, of the type this information class fills in.
    let read = unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    read.is_ok()
        && info.FileAttributes & REPARSE_POINT != 0
        && info.FileAttributes & DIRECTORY == 0
        && info.ReparseTag == IO_REPARSE_TAG_APPEXECLINK
}

pub(super) fn dir_entries(path: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(path) else { return Vec::new() };
    // The bound counts every entry read, readable or not, so a directory that keeps failing
    // cannot keep this loop going.
    entries
        .take(MAX_DIR_ENTRIES)
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

/// True for a fixed local volume or a RAM disk. Network, removable, and optical drives, and
/// letters without a volume, are not local: a query on them can wait on a server or a device.
/// Only the drive's root name is passed; no file on the drive is opened here.
pub(super) fn is_local_drive(letter: char) -> bool {
    if !letter.is_ascii_alphabetic() {
        return false;
    }
    let root = [letter as u16, u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a NUL-terminated UTF-16 string that outlives the call.
    let kind = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
    matches!(kind, DRIVE_FIXED | DRIVE_RAMDISK)
}

pub(super) fn file_version(path: &str) -> Option<String> {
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
    // SAFETY: `block` holds the version resource filled in above and stays alive while `info`,
    // which points into it, is used; the out-pointers refer to live locals.
    let found =
        unsafe { VerQueryValueW(block.as_ptr().cast(), w!("\\"), &mut info, &mut info_len) };
    if !found.as_bool() || info.is_null() || (info_len as usize) < size_of::<VS_FIXEDFILEINFO>() {
        return None;
    }
    // SAFETY: `info` points to at least `size_of::<VS_FIXEDFILEINFO>()` readable bytes inside
    // `block` (checked above). The read is unaligned because `block` is a byte buffer; the
    // type is plain integers, so every bit pattern is valid.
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

pub(super) fn registry_value(hive: RegHive, key: &str, name: &str) -> Option<RegValue> {
    let wide_key = nul_terminated(key)?;
    let wide_name = nul_terminated(name)?;
    // `u32` storage keeps the buffer aligned for UTF-16 and DWORD data.
    let mut data = vec![0u32; 130];
    loop {
        let mut kind = REG_VALUE_TYPE::default();
        let mut byte_len = u32::try_from(data.len() * 4).unwrap_or(MAX_VALUE_BYTES);
        // SAFETY: both names are NUL-terminated UTF-16 strings that outlive the call; `data`
        // is a writable buffer of `byte_len` bytes; the other pointers refer to live locals.
        // `RRF_NOEXPAND` keeps `REG_EXPAND_SZ` data as stored.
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

pub(super) fn registry_subkeys(hive: RegHive, key: &str) -> Option<Vec<String>> {
    let wide_key = nul_terminated(key)?;
    let mut handle = HKEY::default();
    // SAFETY: `wide_key` is a NUL-terminated UTF-16 string that outlives the call and `handle`
    // is a valid out-pointer. `root(hive)` is a predefined key.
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
        // SAFETY: `name` is a writable buffer of `name_len` UTF-16 units; `name_len` is a live
        // local; `key.0` is an open key with enumerate access.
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

/// `CREATE_NO_WINDOW`: `wsl.exe` is a console program; no console window appears for it.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `wsl.exe --list --verbose` from the system directory (spec §6.10 "Discovery"), for at most
/// `timeout`: its output when it exits with status 0.
pub(super) fn wsl_list(timeout: Duration) -> WslListing {
    let Some(dir) = system_directory() else {
        return WslListing::Failed("no Windows system directory".to_owned());
    };
    let program = dir.join("wsl.exe");
    if !program.is_file() {
        return WslListing::NotRun;
    }
    run_listing(&program, &["--list", "--verbose"], timeout)
}

/// Runs `program` with `args`, without a window or input, reading at most
/// [`MAX_WSL_LIST_BYTES`] of its standard output; ends it after `timeout`.
fn run_listing(program: &Path, args: &[&str], timeout: Duration) -> WslListing {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return WslListing::Failed(format!("not started: {}", error.kind())),
    };
    let (output_tx, output_rx) = std::sync::mpsc::channel();
    if let Some(mut stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            let mut buffer = [0u8; 4096];
            // Read to the end, keeping the bound: a full pipe would hold the program up.
            while let Ok(read @ 1..) = stdout.read(&mut buffer) {
                let room = MAX_WSL_LIST_BYTES.saturating_sub(kept.len());
                kept.extend_from_slice(&buffer[..read.min(room)]);
            }
            let _ = output_tx.send(kept);
        });
    }
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) | Err(_) => break None,
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        return WslListing::TimedOut;
    };
    if !status.success() {
        return WslListing::Failed(format!("exit status {:?}", status.code()));
    }
    // The output ends with the program, unless something it started holds the pipe open: the
    // deadline bounds that wait too.
    let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(100));
    match output_rx.recv_timeout(left) {
        Ok(output) => WslListing::Output(output),
        Err(_) => WslListing::TimedOut,
    }
}

/// The Windows system directory, as the operating system reports it.
fn system_directory() -> Option<PathBuf> {
    let mut buffer = vec![0u16; 1024];
    // SAFETY: `buffer` is a writable slice; the function writes at most its length.
    let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if length == 0 || length >= buffer.len() {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buffer[..length])))
}

/// There is no passwd database on Windows.
pub(super) fn passwd_shell() -> Option<String> {
    None
}

/// There is no `/etc/shells` on Windows.
pub(super) fn etc_shells() -> Option<String> {
    None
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
    use windows::Win32::Storage::FileSystem::GetLogicalDrives;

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
        assert_eq!(registry_value(RegHive::CurrentUser, "a\0b", "x"), None);
        assert_eq!(registry_subkeys(RegHive::CurrentUser, "a\0b"), None);
        assert_eq!(file_version("a\0b"), None);
    }

    #[test]
    fn only_files_exist_not_directories_or_missing_paths() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("shell.exe");
        std::fs::write(&file, b"x").expect("write");
        assert!(file_exists(&file.to_string_lossy()));
        assert!(!file_exists(&dir.path().to_string_lossy()));
        assert!(!file_exists(&dir.path().join("missing.exe").to_string_lossy()));
        assert!(!is_app_execution_alias(&file.to_string_lossy()));
    }

    #[test]
    fn dangling_links_do_not_exist() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("target.exe");
        let link = dir.path().join("link.exe");
        std::fs::write(&target, b"x").expect("write");
        // Creating a symbolic link needs Developer Mode or elevation.
        if let Err(error) = std::os::windows::fs::symlink_file(&target, &link) {
            println!("SKIP: cannot create a symbolic link here ({error})");
            return;
        }
        assert!(file_exists(&link.to_string_lossy()), "a live link to a file is a file");
        std::fs::remove_file(&target).expect("remove target");
        assert!(std::fs::symlink_metadata(&link).is_ok(), "the link itself is still there");
        assert!(!file_exists(&link.to_string_lossy()), "a dangling link cannot be started");
    }

    #[test]
    fn app_execution_aliases_exist() {
        // The Store's alias directory; on the development machine it holds `bash.exe` (WSL).
        let aliases = std::env::var_os("LOCALAPPDATA")
            .map(|dir| std::path::PathBuf::from(dir).join(r"Microsoft\WindowsApps"))
            .and_then(|dir| std::fs::read_dir(dir).ok())
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")))
            .filter(|path| is_app_execution_alias(&path.to_string_lossy()))
            .collect::<Vec<_>>();
        let Some(alias) = aliases.first() else {
            println!("SKIP: no app execution alias under %LOCALAPPDATA%\\Microsoft\\WindowsApps");
            return;
        };
        println!("app execution alias: {}", alias.display());
        assert!(file_exists(&alias.to_string_lossy()));
    }

    #[test]
    fn drive_kinds_follow_the_machine() {
        let system_drive = std::env::var("SystemDrive").expect("SystemDrive is set on Windows");
        let letter = system_drive.chars().next().expect("a drive letter");
        assert!(is_local_drive(letter), "the system drive is a fixed volume");
        assert!(is_local_drive(letter.to_ascii_lowercase()));

        for not_a_letter in ['1', ':', '\\', 'é', '\0'] {
            assert!(!is_local_drive(not_a_letter), "{not_a_letter:?}");
        }
        // Letters without a volume are not local.
        // SAFETY: `GetLogicalDrives` takes no arguments and has no preconditions.
        let present = unsafe { GetLogicalDrives() };
        for (bit, letter) in ('A'..='Z').enumerate() {
            if present & (1 << bit) == 0 {
                assert!(!is_local_drive(letter), "{letter}: has no volume");
            }
        }
    }

    /// The runner of `wsl.exe --list --verbose`, with `cmd.exe` standing in for it (an agent
    /// never runs `wsl.exe` on a developer's machine): the output of a success, the status of a
    /// failure, and a program that does not end in time is ended.
    #[test]
    fn the_listing_runner_keeps_output_reports_failures_and_ends_a_slow_program() {
        let cmd = system_directory().expect("a system directory").join("cmd.exe");
        let quick = Duration::from_secs(20);
        match run_listing(&cmd, &["/d", "/c", "echo", "listed"], quick) {
            WslListing::Output(bytes) => assert_eq!(bytes, b"listed\r\n"),
            other => panic!("expected output, got {other:?}"),
        }
        assert!(matches!(
            run_listing(&cmd, &["/d", "/c", "exit", "3"], quick),
            WslListing::Failed(why) if why.contains('3')
        ));
        let started = Instant::now();
        let slow = run_listing(&cmd, &["/d", "/c", "ping", "-n", "30", "127.0.0.1"], quick / 40);
        assert_eq!(slow, WslListing::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10), "ended at its time");
        let missing = run_listing(Path::new(r"C:\no\such\program.exe"), &[], quick);
        assert!(matches!(missing, WslListing::Failed(_)));
    }

    #[test]
    fn directory_listing_names_only_subdirectories() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(dir.path().join("7")).expect("mkdir");
        std::fs::create_dir(dir.path().join("7-preview")).expect("mkdir");
        std::fs::write(dir.path().join("file.txt"), b"x").expect("write");
        let mut names = dir_entries(&dir.path().to_string_lossy());
        names.sort();
        assert_eq!(names, ["7", "7-preview"]);
        assert!(dir_entries(&dir.path().join("missing").to_string_lossy()).is_empty());
    }
}
