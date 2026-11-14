//! The real [`SystemView`] on Linux and macOS: the process environment, the filesystem, the
//! passwd database, and `/etc/shells`. Read-only, and no process is started.

use std::ffi::CStr;
use std::io::Read;
use std::mem::MaybeUninit;
use std::os::unix::fs::PermissionsExt;

use super::{RegHive, RegValue, SystemView};

/// Bounds on what is read: nothing detection needs is larger.
const MAX_ETC_SHELLS_BYTES: u64 = 64 * 1024;
const MAX_PASSWD_BUFFER: usize = 1024 * 1024;
const MAX_DIR_ENTRIES: usize = 1024;

/// The machine this process runs on.
pub(super) struct HostSystem;

impl SystemView for HostSystem {
    fn env(&self, name: &str) -> Option<String> {
        // A name with `=` or NUL cannot be a variable.
        if name.is_empty() || name.contains(['=', '\0']) {
            return None;
        }
        std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
    }

    fn file_exists(&self, path: &str) -> bool {
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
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

    fn file_version(&self, _path: &str) -> Option<String> {
        // Unix executables carry no version metadata, and the shell is never run to ask.
        None
    }

    fn registry_value(&self, _hive: RegHive, _key: &str, _name: &str) -> Option<RegValue> {
        None
    }

    fn registry_subkeys(&self, _hive: RegHive, _key: &str) -> Option<Vec<String>> {
        None
    }

    /// The shell field of the current user's passwd entry, through `getpwuid_r`, so that
    /// directory services (NSS on Linux, Open Directory on macOS) are consulted and not only
    /// the `/etc/passwd` file.
    fn passwd_shell(&self) -> Option<String> {
        let uid = rustix::process::getuid().as_raw();
        let mut buffer = vec![0u8; 1024];
        loop {
            let mut entry = MaybeUninit::<libc::passwd>::uninit();
            let mut result: *mut libc::passwd = std::ptr::null_mut();
            // SAFETY: `entry` is writable storage for one `passwd`, `buffer` is a writable
            // buffer of the length passed, and `result` is a valid out-pointer. All three
            // outlive the call. `getpwuid_r` is the thread-safe lookup.
            let status = unsafe {
                libc::getpwuid_r(
                    uid,
                    entry.as_mut_ptr(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    &mut result,
                )
            };
            if status == libc::ERANGE && buffer.len() < MAX_PASSWD_BUFFER {
                buffer.resize(buffer.len() * 4, 0);
                continue;
            }
            if status != 0 || result.is_null() {
                return None;
            }
            // SAFETY: on success `result` points to `entry`, which `getpwuid_r` initialized.
            let shell = unsafe { (*result).pw_shell };
            if shell.is_null() {
                return None;
            }
            // SAFETY: `pw_shell` is a NUL-terminated string stored in `buffer`, which is
            // still alive and unmodified; the text is copied before `buffer` is dropped.
            let shell = unsafe { CStr::from_ptr(shell) }.to_string_lossy().into_owned();
            return Some(shell);
        }
    }

    fn etc_shells(&self) -> Option<String> {
        let file = std::fs::File::open("/etc/shells").ok()?;
        let mut bytes = Vec::new();
        file.take(MAX_ETC_SHELLS_BYTES).read_to_end(&mut bytes).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }
}
