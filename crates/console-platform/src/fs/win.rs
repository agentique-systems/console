//! Windows file semantics (spec §10.1): `FlushFileBuffers` + `MoveFileExW`, owner-only DACLs,
//! and `\\?\` long paths.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::OnceLock;

use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, ERROR_SUCCESS,
    GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, TOKEN_INFORMATION_CLASS, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenOwner,
    TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    MoveFileExW,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{PCWSTR, PWSTR};

/// `ACCESS_ALLOWED_ACE_TYPE` from `winnt.h`.
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

/// Converts a `windows` crate error to an [`io::Error`] carrying the Win32 error code.
///
/// The crate's own `From` conversion stores the `HRESULT`, which would hide the code from
/// [`is_transient_os`] and from `io::ErrorKind`.
fn win_err(err: windows::core::Error) -> io::Error {
    let hresult = err.code().0 as u32;
    // FACILITY_WIN32 HRESULTs are 0x8007_xxxx with the Win32 code in the low word.
    if hresult & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((hresult & 0xFFFF) as i32)
    } else {
        io::Error::other(err)
    }
}

pub(super) fn is_transient_os(err: &io::Error) -> bool {
    let Some(code) = err.raw_os_error() else { return false };
    [ERROR_SHARING_VIOLATION.0, ERROR_LOCK_VIOLATION.0, ERROR_ACCESS_DENIED.0]
        .contains(&(code as u32))
}

/// Absolute, normalized, `\\?\`-prefixed form of `path`.
pub(super) fn long_path(path: &Path) -> io::Result<PathBuf> {
    // `absolute` normalizes through GetFullPathNameW: separators, `.` and `..`, the current
    // directory. A path that is already verbatim comes back unchanged.
    let absolute = std::path::absolute(path)?;
    let mut components = absolute.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Ok(absolute);
    };
    let verbatim = match prefix.kind() {
        Prefix::Disk(_) => {
            let mut out = OsString::from(r"\\?\");
            out.push(absolute.as_os_str());
            out
        }
        Prefix::UNC(server, share) => {
            let mut out = OsString::from(r"\\?\UNC\");
            out.push(server);
            out.push(r"\");
            out.push(share);
            // What is left starts with the root separator.
            out.push(components.as_path().as_os_str());
            out
        }
        // Already verbatim, or a device namespace path that has no verbatim form.
        _ => return Ok(absolute),
    };
    Ok(PathBuf::from(verbatim))
}

/// Whether `path` is on the `\\wsl.localhost\` or legacy `\\wsl$\` share, in plain or
/// `\\?\UNC\` form. Looks at the text only.
pub(super) fn is_wsl_share(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let server = match prefix.kind() {
        Prefix::UNC(server, _) | Prefix::VerbatimUNC(server, _) => server,
        _ => return false,
    };
    server.eq_ignore_ascii_case("wsl.localhost") || server.eq_ignore_ascii_case("wsl$")
}

/// NUL-terminated UTF-16 form of [`long_path`], for Win32 calls.
fn wide(path: &Path) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = long_path(path)?.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL character"));
    }
    wide.push(0);
    Ok(wide)
}

pub(super) fn sync_file(file: &File) -> io::Result<()> {
    // `File::sync_all` is `FlushFileBuffers` on Windows.
    file.sync_all()
}

pub(super) fn rename_replace(from: &Path, to: &Path) -> io::Result<()> {
    let from = wide(from)?;
    let to = wide(to)?;
    // SAFETY: both pointers refer to NUL-terminated UTF-16 buffers that outlive the call.
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(win_err)
}

/// Makes a finished rename to `path` durable by flushing the renamed file itself.
///
/// The documentation of `MoveFileExW` (learn.microsoft.com, "MoveFileExW function") says of
/// `MOVEFILE_WRITE_THROUGH`: "The function does not return until the file is actually moved on
/// the disk. Setting this value guarantees that a move performed as a copy and delete
/// operation is flushed to disk before the function returns." The explicit guarantee covers
/// only a move done as copy and delete (another volume); for a rename on the same volume, which
/// is all `publish_atomic` does, it says nothing clear. So the renamed file is flushed after
/// the rename: `FlushFileBuffers` "writes all the buffered information for a specified file to
/// the device" (learn.microsoft.com, "FlushFileBuffers function"), and needs a handle with
/// `GENERIC_WRITE`, hence the reopen for writing. The only stronger flush Windows documents,
/// a handle to the whole volume, requires administrative privileges.
pub(super) fn sync_renamed(path: &Path) -> io::Result<()> {
    let file = std::fs::OpenOptions::new().write(true).open(long_path(path)?)?;
    sync_file(&file)
}

/// The identity of this process, read once from its access token.
struct Identity {
    /// A `TOKEN_USER` followed by the SID it points to. `u64` elements give the alignment the
    /// structure needs; the heap allocation never moves, so the embedded pointer stays valid.
    token_user: Vec<u64>,
    /// A `TOKEN_OWNER` followed by its SID: the owner Windows gives to objects this process
    /// creates without naming one. It is the user, except in an elevated process, where it is
    /// normally the Administrators group.
    token_owner: Vec<u64>,
    /// The user's SID in `S-1-5-21-…` form, for building SDDL strings.
    user_string: String,
}

impl Identity {
    fn user(&self) -> PSID {
        // SAFETY: `token_user` was filled by GetTokenInformation(TokenUser), is at least
        // `size_of::<TOKEN_USER>()` bytes, and is aligned for `TOKEN_USER`.
        unsafe { (*self.token_user.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn default_owner(&self) -> PSID {
        // SAFETY: `token_owner` was filled by GetTokenInformation(TokenOwner), is at least
        // `size_of::<TOKEN_OWNER>()` bytes, and is aligned for `TOKEN_OWNER`.
        unsafe { (*self.token_owner.as_ptr().cast::<TOKEN_OWNER>()).Owner }
    }
}

fn identity() -> io::Result<&'static Identity> {
    static IDENTITY: OnceLock<Identity> = OnceLock::new();
    if let Some(identity) = IDENTITY.get() {
        return Ok(identity);
    }
    let identity = query_identity()?;
    Ok(IDENTITY.get_or_init(|| identity))
}

/// Reads one variable-length token information class into an 8-byte-aligned buffer.
fn token_information(
    token: HANDLE,
    class: TOKEN_INFORMATION_CLASS,
    min_len: usize,
) -> io::Result<Vec<u64>> {
    let mut len = 0u32;
    // SAFETY: `token` is a valid token handle; a null buffer of length 0 asks only for the
    // required size, written to `len`. The call is expected to fail with
    // ERROR_INSUFFICIENT_BUFFER.
    let _ = unsafe { GetTokenInformation(token, class, None, 0, &mut len) };
    if (len as usize) < min_len {
        return Err(io::Error::other("GetTokenInformation reported no size"));
    }
    let mut buffer = vec![0u64; (len as usize).div_ceil(size_of::<u64>())];
    // SAFETY: `token` is a valid token handle and the buffer is writable and at least `len`
    // bytes long.
    unsafe { GetTokenInformation(token, class, Some(buffer.as_mut_ptr().cast()), len, &mut len) }
        .map_err(win_err)?;
    Ok(buffer)
}

fn query_identity() -> io::Result<Identity> {
    let mut token = HANDLE::default();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that is always valid, and `token` is a
    // valid out-pointer.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(win_err)?;
    // SAFETY: OpenProcessToken succeeded, so `token` is a handle this function owns.
    let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
    let token_handle = HANDLE(token.as_raw_handle());

    let token_user = token_information(token_handle, TokenUser, size_of::<TOKEN_USER>())?;
    let token_owner = token_information(token_handle, TokenOwner, size_of::<TOKEN_OWNER>())?;
    let identity = Identity { token_user, token_owner, user_string: String::new() };

    let mut sid_string = PWSTR::null();
    // SAFETY: `user()` points to the valid SID inside `token_user`; `sid_string` is a valid
    // out-pointer that receives a LocalAlloc'd string.
    unsafe { ConvertSidToStringSidW(identity.user(), &mut sid_string) }.map_err(win_err)?;
    // SAFETY: the call succeeded, so `sid_string` is a NUL-terminated UTF-16 string.
    let user_string = unsafe { sid_string.to_string() };
    // SAFETY: `sid_string` was allocated by ConvertSidToStringSidW with LocalAlloc and is not
    // used after this point.
    unsafe { LocalFree(Some(HLOCAL(sid_string.0.cast()))) };
    let user_string = user_string.map_err(io::Error::other)?;
    Ok(Identity { user_string, ..identity })
}

/// A self-relative security descriptor allocated by Win32 and freed with `LocalFree`.
struct LocalDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for LocalDescriptor {
    fn drop(&mut self) {
        // SAFETY: the pointer was returned by a Win32 function that documents LocalFree as its
        // deallocator, and it is freed exactly once.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// Builds the owner-only security descriptor: owner = current user, protected DACL with a
/// single full-access entry for that user. Directories pass the entry on to their children.
fn private_descriptor(directory: bool) -> io::Result<LocalDescriptor> {
    let sid = &identity()?.user_string;
    // O: owner. D:P protected DACL (nothing inherited from the parent).
    // A = allow, OICI = inherited by files and subdirectories, FA = FILE_ALL_ACCESS.
    let inherit = if directory { "OICI" } else { "" };
    let sddl = format!("O:{sid}D:P(A;{inherit};FA;;;{sid})");
    let sddl: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` is NUL-terminated UTF-16 and `descriptor` is a valid out-pointer.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .map_err(win_err)?;
    Ok(LocalDescriptor(descriptor))
}

fn security_attributes(descriptor: &LocalDescriptor) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.0,
        bInheritHandle: false.into(),
    }
}

pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
    let path = wide(path)?;
    let descriptor = private_descriptor(true)?;
    let attributes = security_attributes(&descriptor);
    // SAFETY: `path` is NUL-terminated UTF-16; `attributes` and the descriptor it points to
    // live until the call returns.
    unsafe { CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attributes)) }.map_err(win_err)
}

pub(super) fn create_private_file(path: &Path) -> io::Result<File> {
    let path = wide(path)?;
    let descriptor = private_descriptor(false)?;
    let attributes = security_attributes(&descriptor);
    // SAFETY: `path` is NUL-terminated UTF-16; `attributes` and the descriptor it points to
    // live until the call returns.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            // The same sharing std uses, so the file can be renamed and reopened while open.
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            Some(&attributes),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(win_err)?;
    // SAFETY: CreateFileW succeeded, so `handle` is a valid file handle owned by nobody else.
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

pub(super) fn is_private(path: &Path) -> io::Result<bool> {
    let identity = identity()?;
    let path = wide(path)?;
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `path` is NUL-terminated UTF-16 and every out-pointer is valid. On success
    // `owner` and `dacl` point into `descriptor`, which is freed by `LocalDescriptor`.
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(path.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    let _descriptor = LocalDescriptor(descriptor);

    // The owner may always rewrite the DACL, so it has to be this process's own identity: the
    // user, or the default owner of everything the process creates (the Administrators group
    // when elevated). Files that other code creates inside a private directory, such as
    // SQLite's write-ahead log, get that default owner together with the inherited DACL.
    if owner.is_invalid() {
        return Ok(false);
    }
    let owned = [identity.user(), identity.default_owner()].into_iter().any(|own| {
        // SAFETY: both are valid SIDs: `owner` inside the descriptor that is still alive, and
        // a cached SID from this process's token.
        unsafe { EqualSid(owner, own) }.is_ok()
    });
    if !owned {
        return Ok(false);
    }
    // A missing DACL grants everyone full access.
    if dacl.is_null() {
        return Ok(false);
    }
    // SAFETY: `dacl` is non-null and points to a valid ACL inside the live descriptor.
    let ace_count = unsafe { (*dacl).AceCount };
    for index in 0..u32::from(ace_count) {
        let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `dacl` is a valid ACL and `index` is below its entry count.
        unsafe { GetAce(dacl, index, &mut ace) }.map_err(win_err)?;
        // SAFETY: every ACE starts with an ACE_HEADER.
        let header = unsafe { *ace.cast::<ACE_HEADER>() };
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
            return Ok(false);
        }
        // SAFETY: the type was checked, so this is an ACCESS_ALLOWED_ACE whose trustee SID
        // starts at `SidStart`.
        let trustee =
            unsafe { PSID((&raw mut (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast()) };
        // SAFETY: both pointers are valid SIDs (see above).
        if unsafe { EqualSid(trustee, identity.user()) }.is_err() {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;

    /// Reads the owner and DACL of `path` back as an SDDL string.
    fn sddl_of(path: &Path) -> String {
        let path = wide(path).unwrap();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        // SAFETY: `path` is NUL-terminated UTF-16 and `descriptor` is a valid out-pointer.
        let status = unsafe {
            GetNamedSecurityInfoW(
                PCWSTR(path.as_ptr()),
                SE_FILE_OBJECT,
                info,
                None,
                None,
                None,
                None,
                &mut descriptor,
            )
        };
        assert_eq!(status, ERROR_SUCCESS);
        let descriptor = LocalDescriptor(descriptor);
        let mut text = PWSTR::null();
        // SAFETY: `descriptor` is a valid security descriptor and `text` a valid out-pointer.
        unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor.0,
                SDDL_REVISION_1,
                info,
                &mut text,
                None,
            )
        }
        .unwrap();
        // SAFETY: the call succeeded, so `text` is a NUL-terminated UTF-16 string.
        let sddl = unsafe { text.to_string() }.unwrap();
        // SAFETY: `text` was allocated with LocalAlloc by the call above; not used afterwards.
        unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
        sddl
    }

    #[test]
    fn private_file_dacl_reads_back_as_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.bin");
        drop(create_private_file(&path).unwrap());
        let sid = &identity().unwrap().user_string;
        // P = protected: nothing is inherited from the temp directory's ACL.
        assert_eq!(sddl_of(&path), format!("O:{sid}D:P(A;;FA;;;{sid})"));
    }

    #[test]
    fn private_dir_dacl_reads_back_as_owner_only_and_children_inherit_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private");
        create_private_dir(&path).unwrap();
        let sid = &identity().unwrap().user_string;
        assert_eq!(sddl_of(&path), format!("O:{sid}D:P(A;OICI;FA;;;{sid})"));

        // A file created inside by ordinary means (as SQLite does for its WAL) inherits the
        // single entry, marked ID = inherited. Its owner is the process default: the user, or
        // BA (Administrators) when the tests run elevated.
        let child = path.join("plain.txt");
        std::fs::write(&child, b"x").unwrap();
        let child_sddl = sddl_of(&child);
        let (owner, dacl) = child_sddl.split_once("D:").unwrap();
        assert!(owner == format!("O:{sid}") || owner == "O:BA", "unexpected owner: {child_sddl}");
        assert_eq!(dacl.trim_start_matches("AI"), format!("(A;ID;FA;;;{sid})"), "{child_sddl}");
        assert!(is_private(&child).unwrap());
        assert!(is_private(&path).unwrap());
    }

    #[test]
    fn win_err_keeps_the_win32_code() {
        let err = win_err(windows::core::Error::from_hresult(windows::core::HRESULT(
            0x8007_0020_u32 as i32,
        )));
        assert_eq!(err.raw_os_error(), Some(32));
        assert!(is_transient_os(&err));
        let other = win_err(windows::core::Error::from_hresult(windows::core::HRESULT(
            0x8000_4005_u32 as i32,
        )));
        assert_eq!(other.raw_os_error(), None);
        assert!(!is_transient_os(&other));
    }

    #[test]
    fn wsl_shares_are_recognized_in_every_spelling() {
        for inside in [
            r"\\wsl.localhost\Ubuntu\home\user\console",
            r"\\WSL.LOCALHOST\Ubuntu",
            r"\\wsl$\Ubuntu\home",
            r"\\?\UNC\wsl.localhost\Ubuntu\home",
            r"\\?\UNC\wsl$\Debian\x",
            "//wsl.localhost/Ubuntu/home",
        ] {
            assert!(is_wsl_share(Path::new(inside)), "{inside}");
            // The long-path form of a WSL path is still a WSL path.
            assert!(is_wsl_share(&long_path(Path::new(inside)).unwrap()), "{inside}");
        }
        for outside in [
            r"C:\Users\user\AppData\Local\Console",
            r"\\?\C:\wsl.localhost\Ubuntu",
            r"\\server\share\wsl.localhost",
            r"\\wsl.localhost.example.com\share\x",
            r"relative\wsl$\path",
            "",
        ] {
            assert!(!is_wsl_share(Path::new(outside)), "{outside}");
        }
    }

    #[test]
    fn long_path_adds_the_verbatim_prefix_once() {
        assert_eq!(long_path(Path::new(r"C:\a\.\b\..\c")).unwrap(), Path::new(r"\\?\C:\a\c"));
        assert_eq!(long_path(Path::new("C:/a/b")).unwrap(), Path::new(r"\\?\C:\a\b"));
        assert_eq!(long_path(Path::new(r"\\?\C:\a\b")).unwrap(), Path::new(r"\\?\C:\a\b"));
        assert_eq!(
            long_path(Path::new(r"\\server\share\dir\f.txt")).unwrap(),
            Path::new(r"\\?\UNC\server\share\dir\f.txt")
        );
        let relative = long_path(Path::new("some_dir")).unwrap();
        assert!(relative.as_os_str().to_string_lossy().starts_with(r"\\?\"));
        assert!(relative.ends_with("some_dir"));
    }
}
