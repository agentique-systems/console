//! Windows: the current user's SID, owner-only security descriptors, and private directories
//! (spec §10.1 "User-only permissions": a DACL owned by and granting access only to the user).

use std::ffi::{OsStr, c_void};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr;

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    GetNamedSecurityInfoW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT,
    SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl,
    GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, GetTokenInformation,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER,
    TokenIntegrityLevel, TokenUser,
};
use windows::Win32::Storage::FileSystem::CreateDirectoryW;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{BOOL, PCWSTR, PWSTR};

use super::DirsError;

/// `ACCESS_ALLOWED_ACE_TYPE` from `winnt.h`.
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

/// Converts a `windows` crate error to [`io::Error`], keeping the Win32 error code when the
/// `HRESULT` wraps one.
pub(crate) fn io_error(error: windows::core::Error) -> io::Error {
    // Bit-for-bit reinterpretation of the HRESULT.
    let hresult = error.code().0.cast_unsigned();
    if hresult >> 16 == 0x8007 {
        io::Error::from_raw_os_error((hresult & 0xFFFF).cast_signed())
    } else {
        io::Error::other(error)
    }
}

/// `text` as a NUL-terminated UTF-16 string.
pub(crate) fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

/// A SID read from the current process's token: the user, or the integrity level.
pub(crate) struct UserSid {
    /// A `TOKEN_USER` or `TOKEN_MANDATORY_LABEL` structure followed by the SID it points to.
    /// Both start with a `SID_AND_ATTRIBUTES`. `u64` elements give the buffer the pointer
    /// alignment the structure needs.
    buffer: Vec<u64>,
}

impl UserSid {
    /// The SID of the user the current process runs as.
    pub(crate) fn current() -> io::Result<Self> {
        Self::from_token(TokenUser)
    }

    /// The SID of the current process's mandatory integrity level (`S-1-16-…`).
    pub(crate) fn integrity_level() -> io::Result<Self> {
        Self::from_token(TokenIntegrityLevel)
    }

    fn from_token(class: TOKEN_INFORMATION_CLASS) -> io::Result<Self> {
        let mut token = HANDLE::default();
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that is always valid, and `token`
        // is a valid out-pointer.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(io_error)?;
        // SAFETY: `token` is an open handle that this function now owns.
        let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
        let token = HANDLE(token.as_raw_handle());

        let mut needed = 0u32;
        // SAFETY: a size query with no buffer; `needed` is a valid out-pointer. The call fails
        // with ERROR_INSUFFICIENT_BUFFER by design, so its result is ignored.
        let _ = unsafe { GetTokenInformation(token, class, None, 0, &mut needed) };
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
        // SAFETY: `buffer` is writable for at least `needed` bytes.
        unsafe {
            GetTokenInformation(token, class, Some(buffer.as_mut_ptr().cast()), needed, &mut needed)
        }
        .map_err(io_error)?;
        Ok(Self { buffer })
    }

    /// The SID. Valid for as long as `self` lives.
    pub(crate) fn as_psid(&self) -> PSID {
        // SAFETY: `GetTokenInformation` wrote a structure that starts with a
        // `SID_AND_ATTRIBUTES` (as `TOKEN_USER` does) at the start of the buffer, and the
        // buffer is non-empty and aligned for it.
        unsafe { (*self.buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    /// The SID in string form (`S-1-5-21-…`).
    pub(crate) fn to_string_sid(&self) -> io::Result<String> {
        let mut text = PWSTR::null();
        // SAFETY: the SID is valid while `self` lives, and `text` is a valid out-pointer.
        unsafe { ConvertSidToStringSidW(self.as_psid(), &mut text) }.map_err(io_error)?;
        // SAFETY: on success `text` is a NUL-terminated string.
        let sid = unsafe { text.to_string() };
        // SAFETY: `text` was allocated by `ConvertSidToStringSidW` with `LocalAlloc` and is not
        // used after this point.
        unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
        sid.map_err(io::Error::other)
    }
}

/// A self-relative security descriptor allocated by the system.
pub(crate) struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl SecurityDescriptor {
    /// A descriptor owned by `sid` with a protected DACL whose only entry grants `rights` to
    /// `sid`. `ace_flags` and `rights` use SDDL syntax, e.g. `"OICI"` and `"FA"` for a
    /// directory whose children inherit the entry, or `""` and `"GA"` for a kernel object.
    pub(crate) fn user_only(sid: &str, ace_flags: &str, rights: &str) -> io::Result<Self> {
        Self::from_sddl(&format!("O:{sid}D:P(A;{ace_flags};{rights};;;{sid})"))
    }

    /// Like [`Self::user_only`] for a kernel object, plus a mandatory label at integrity level
    /// `level` (a SID string, `S-1-16-…`) with no-write-up and no-read-up: a process of the
    /// same user at a lower integrity level can neither change nor read the object.
    pub(crate) fn user_only_labelled(sid: &str, level: &str) -> io::Result<Self> {
        Self::from_sddl(&format!("O:{sid}D:P(A;;GA;;;{sid})S:(ML;;NWNR;;;{level})"))
    }

    fn from_sddl(sddl: &str) -> io::Result<Self> {
        let sddl = wide(OsStr::new(sddl));
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is NUL-terminated and `descriptor` is a valid out-pointer.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(io_error)?;
        Ok(Self(descriptor))
    }

    /// Security attributes that point at this descriptor, for a non-inheritable handle.
    /// They must not be used after `self` is dropped.
    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor was allocated with `LocalAlloc` by the system and is owned by
        // `self`.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// Whether the kernel object behind `handle` (opened with `READ_CONTROL`) is owned by `user`.
pub(crate) fn kernel_object_owned_by(handle: HANDLE, user: &UserSid) -> io::Result<bool> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `handle` is an open handle and the out-pointers are valid.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0.cast_signed()));
    }
    // `owner` points into `descriptor`; keep it alive until the comparison is done.
    let _descriptor = LocalGuard(descriptor);
    // SAFETY: both SIDs are valid: `owner` points into `descriptor`, the other into `user`.
    Ok(!owner.is_invalid() && unsafe { EqualSid(owner, user.as_psid()) }.is_ok())
}

/// Creates `path` with an owner-only DACL, or tightens the DACL of an existing directory.
/// Missing parents are created with inherited permissions.
pub(super) fn create_private_dir(path: &Path) -> Result<(), DirsError> {
    let create = |source| DirsError::Create { path: path.to_owned(), source };
    let permissions = |source| DirsError::Permissions { path: path.to_owned(), source };

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(create)?;
    }
    let user = UserSid::current().map_err(permissions)?;
    let sid = user.to_string_sid().map_err(permissions)?;
    // "FA" (file all access) rather than "GA": a generic right in an inheritable entry is
    // split into two entries when the directory is created.
    let descriptor = SecurityDescriptor::user_only(&sid, "OICI", "FA").map_err(permissions)?;
    let attributes = descriptor.attributes();
    let wide_path = wide(path.as_os_str());

    // SAFETY: `wide_path` is NUL-terminated; `attributes` points at `descriptor`, which is
    // alive for the whole call.
    match unsafe { CreateDirectoryW(PCWSTR(wide_path.as_ptr()), Some(&attributes)) } {
        Ok(()) => Ok(()),
        Err(error) if error.code() == ERROR_ALREADY_EXISTS.to_hresult() => {
            if !path.is_dir() {
                return Err(DirsError::NotOwned { path: path.to_owned() });
            }
            // Rewriting the DACL of a large data directory re-propagates it to every child,
            // so do it only when the directory is not already private.
            if is_user_only(&wide_path, &user).map_err(permissions)? {
                return Ok(());
            }
            restrict(&wide_path, &descriptor).map_err(permissions)
        }
        Err(error) => Err(create(io_error(error))),
    }
}

/// Frees a system-allocated security descriptor on drop.
struct LocalGuard(PSECURITY_DESCRIPTOR);

impl Drop for LocalGuard {
    fn drop(&mut self) {
        // SAFETY: the pointer came from `GetNamedSecurityInfoW`, which allocates with
        // `LocalAlloc`, and nothing uses it after the guard is dropped.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// Whether the directory is owned by `user` and has a protected DACL that consists only of
/// access-allowed entries for `user`.
fn is_user_only(wide_path: &[u16], user: &UserSid) -> io::Result<bool> {
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `wide_path` is NUL-terminated and all out-pointers are valid.
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(wide_path.as_ptr()),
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
        return Err(io::Error::from_raw_os_error(status.0.cast_signed()));
    }
    // `owner` and `dacl` point into `descriptor`; keep it alive until the end of the function.
    let _descriptor = LocalGuard(descriptor);

    // A missing DACL grants access to everyone.
    if dacl.is_null() {
        return Ok(false);
    }
    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: `descriptor` is a valid security descriptor; the out-pointers are valid.
    unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }
        .map_err(io_error)?;
    if control & SE_DACL_PROTECTED.0 == 0 {
        return Ok(false);
    }
    // SAFETY: both SIDs are valid: `owner` points into `descriptor`, the other into `user`.
    if unsafe { EqualSid(owner, user.as_psid()) }.is_err() {
        return Ok(false);
    }

    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `dacl` is a valid ACL and `info` is writable for the size passed.
    unsafe {
        GetAclInformation(
            dacl,
            ptr::from_mut(&mut info).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    }
    .map_err(io_error)?;
    if info.AceCount == 0 {
        return Ok(false);
    }
    for index in 0..info.AceCount {
        let mut ace: *mut c_void = ptr::null_mut();
        // SAFETY: `dacl` is a valid ACL and `index` is below its entry count.
        unsafe { GetAce(dacl, index, &mut ace) }.map_err(io_error)?;
        // SAFETY: every ACE starts with an `ACE_HEADER`.
        let header = unsafe { ace.cast::<ACE_HEADER>().read_unaligned() };
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
            return Ok(false);
        }
        // SAFETY: an access-allowed ACE is an `ACCESS_ALLOWED_ACE`, whose `SidStart` field is
        // the first word of the trustee SID.
        let trustee = unsafe { &raw mut (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart };
        // SAFETY: `trustee` points at a valid SID inside the ACL; the user SID is valid.
        if unsafe { EqualSid(PSID(trustee.cast()), user.as_psid()) }.is_err() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Replaces owner and DACL of an existing directory with those of `descriptor`, and stops
/// inheritance from the parent.
fn restrict(wide_path: &[u16], descriptor: &SecurityDescriptor) -> io::Result<()> {
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut present = BOOL::default();
    let mut defaulted = BOOL::default();
    // SAFETY: `descriptor` is a valid security descriptor; the out-pointers are valid.
    unsafe { GetSecurityDescriptorOwner(descriptor.0, &mut owner, &mut defaulted) }
        .map_err(io_error)?;
    // SAFETY: as above.
    unsafe { GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted) }
        .map_err(io_error)?;
    // SAFETY: `wide_path` is NUL-terminated; `owner` and `dacl` point into `descriptor`, which
    // outlives the call.
    let status = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(wide_path.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            Some(owner),
            None,
            Some(dacl),
            None,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status.0.cast_signed()))
    }
}
