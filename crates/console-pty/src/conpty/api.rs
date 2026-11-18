//! Loading the ConPTY entry points: the pinned side-by-side `conpty.dll` by absolute path, or
//! the in-box implementation in `kernel32.dll` (spec §5.3, §11.2, §13.2, ADR-111, ADR-018).

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{HANDLE, HMODULE};
use windows::Win32::System::Console::{COORD, HPCON};
use windows::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{HRESULT, PCSTR, PCWSTR, s, w};

use super::ConptyError;
use crate::pin;

/// `CreatePseudoConsole` / `ConptyCreatePseudoConsole`.
pub(crate) type CreateFn =
    unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;
/// `ResizePseudoConsole` / `ConptyResizePseudoConsole`.
pub(crate) type ResizeFn = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
/// `ClosePseudoConsole` / `ConptyClosePseudoConsole`.
pub(crate) type CloseFn = unsafe extern "system" fn(HPCON);

/// Which ConPTY implementation to use (spec §11.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConptyBuild {
    /// The pinned side-by-side pair (`conpty.dll` + `OpenConsole.exe`) in `dir`, which must be
    /// an absolute path. This is the default for native Windows sessions (spec §5.3 MUST 1).
    Pinned {
        /// Absolute directory that holds both files.
        dir: PathBuf,
    },
    /// The implementation that ships with Windows (`kernel32.dll` + `conhost.exe`): the
    /// supported fallback with known limitations (spec §11.2, ADR-111).
    Inbox,
}

/// The loaded ConPTY function table.
///
/// Cloning is cheap. A loaded `conpty.dll` stays loaded for the life of the process: the
/// library caches its console-host path on first use, and sessions may outlive this value.
#[derive(Clone)]
pub struct ConptyApi {
    build: ConptyBuild,
    module_path: PathBuf,
    pub(crate) create: CreateFn,
    pub(crate) resize: ResizeFn,
    pub(crate) close: CloseFn,
}

impl std::fmt::Debug for ConptyApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConptyApi")
            .field("build", &self.build)
            .field("module_path", &self.module_path)
            .finish_non_exhaustive()
    }
}

impl ConptyApi {
    /// Loads the entry points of `build`.
    ///
    /// For [`ConptyBuild::Pinned`], `conpty.dll` is loaded **by absolute path only**, and its
    /// own imports resolve from its directory and System32, never from the current directory
    /// or `PATH` (spec §13.2 "Windows DLL loading"). A missing `OpenConsole.exe` is an error:
    /// the library would otherwise start the in-box `conhost.exe` without telling anyone.
    pub fn load(build: &ConptyBuild) -> Result<ConptyApi, ConptyError> {
        match build {
            ConptyBuild::Pinned { dir } => Self::load_pinned(dir),
            ConptyBuild::Inbox => Self::load_inbox(),
        }
    }

    fn load_pinned(dir: &Path) -> Result<ConptyApi, ConptyError> {
        if !dir.is_absolute() {
            return Err(ConptyError::NotAbsolute {
                what: "the pinned ConPTY directory",
                path: dir.to_path_buf(),
            });
        }
        let dll = dir.join(pin::DLL_NAME);
        if !dll.is_file() {
            return Err(ConptyError::DllMissing(dll));
        }
        check_host(dir)?;

        let dll_w = wide_nul(dll.as_os_str())?;
        // SAFETY: `dll_w` is a NUL-terminated UTF-16 string that outlives the call. The flags
        // restrict the search for the DLL's own imports to its directory and System32; with
        // LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR the path must be absolute, which was checked above.
        let module = unsafe {
            LoadLibraryExW(
                PCWSTR(dll_w.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map_err(|source| ConptyError::Load { path: dll.clone(), source })?;

        let module_path = module_file_name(module)?;
        if !same_file(&module_path, &dll) {
            return Err(ConptyError::ModuleMismatch { expected: dll, actual: module_path });
        }

        // SAFETY: the export names and signatures are those of `inc/conpty.h` in the pinned
        // package (ADR-111); `module` is the library that was just loaded and is never freed.
        unsafe {
            Ok(ConptyApi {
                build: ConptyBuild::Pinned { dir: dir.to_path_buf() },
                create: std::mem::transmute::<RawProc, CreateFn>(export(
                    module,
                    &module_path,
                    s!("ConptyCreatePseudoConsole"),
                    "ConptyCreatePseudoConsole",
                )?),
                resize: std::mem::transmute::<RawProc, ResizeFn>(export(
                    module,
                    &module_path,
                    s!("ConptyResizePseudoConsole"),
                    "ConptyResizePseudoConsole",
                )?),
                close: std::mem::transmute::<RawProc, CloseFn>(export(
                    module,
                    &module_path,
                    s!("ConptyClosePseudoConsole"),
                    "ConptyClosePseudoConsole",
                )?),
                module_path,
            })
        }
    }

    fn load_inbox() -> Result<ConptyApi, ConptyError> {
        // SAFETY: the name is a static NUL-terminated string. kernel32.dll is loaded in every
        // Win32 process, so this only looks up the existing module and searches no directory.
        let module = unsafe { GetModuleHandleW(w!("kernel32.dll")) }
            .map_err(ConptyError::os("GetModuleHandleW(kernel32.dll)"))?;
        let module_path = module_file_name(module)?;
        // SAFETY: the export names and signatures are those documented for kernel32
        // (consoleapi.h); kernel32.dll is never unloaded.
        unsafe {
            Ok(ConptyApi {
                build: ConptyBuild::Inbox,
                create: std::mem::transmute::<RawProc, CreateFn>(export(
                    module,
                    &module_path,
                    s!("CreatePseudoConsole"),
                    "CreatePseudoConsole",
                )?),
                resize: std::mem::transmute::<RawProc, ResizeFn>(export(
                    module,
                    &module_path,
                    s!("ResizePseudoConsole"),
                    "ResizePseudoConsole",
                )?),
                close: std::mem::transmute::<RawProc, CloseFn>(export(
                    module,
                    &module_path,
                    s!("ClosePseudoConsole"),
                    "ClosePseudoConsole",
                )?),
                module_path,
            })
        }
    }

    /// The build this table was loaded for.
    pub fn build(&self) -> &ConptyBuild {
        &self.build
    }

    /// Full path of the module the entry points come from, as reported by the OS:
    /// `<pinned dir>\conpty.dll`, or `kernel32.dll` in System32 for the in-box build.
    pub fn module_path(&self) -> &Path {
        &self.module_path
    }

    /// Path of the console host this build must start: `<pinned dir>\OpenConsole.exe`, or
    /// `None` for the in-box build (Windows starts its own `conhost.exe`).
    pub fn host_path(&self) -> Option<PathBuf> {
        match &self.build {
            ConptyBuild::Pinned { dir } => Some(dir.join(pin::HOST_NAME)),
            ConptyBuild::Inbox => None,
        }
    }

    /// The bytes this build's console host writes to a new session's output before any byte of
    /// the child (spec §5.3 "ConPTY caveat" MUST 3): [`pin::STARTUP_NOISE`] for the pinned
    /// build, nothing for the in-box build.
    ///
    /// The in-box host of Windows 10 emits nothing at creation. It prefixes its first rendered
    /// frame with a clear-screen preamble instead, which cannot be told apart from the frame at
    /// this level (ADR-111 "Known limitations").
    pub fn startup_noise(&self) -> &'static [u8] {
        match &self.build {
            ConptyBuild::Pinned { .. } => pin::STARTUP_NOISE,
            ConptyBuild::Inbox => b"",
        }
    }

    /// Fails if the pinned console host has disappeared since [`ConptyApi::load`].
    ///
    /// `conpty.dll` decides which host to start on its first `CreatePseudoConsole` call and
    /// caches the answer for the life of the process. Checking before every call guarantees
    /// that the cached answer can only ever be `OpenConsole.exe`.
    pub(crate) fn ensure_host(&self) -> Result<(), ConptyError> {
        match &self.build {
            ConptyBuild::Pinned { dir } => check_host(dir),
            ConptyBuild::Inbox => Ok(()),
        }
    }
}

fn check_host(dir: &Path) -> Result<(), ConptyError> {
    let host = dir.join(pin::HOST_NAME);
    if host.is_file() { Ok(()) } else { Err(ConptyError::HostMissing(host)) }
}

/// A non-null `FARPROC`.
type RawProc = unsafe extern "system" fn() -> isize;

fn export(
    module: HMODULE,
    module_path: &Path,
    name: PCSTR,
    display: &'static str,
) -> Result<RawProc, ConptyError> {
    // SAFETY: `module` is a valid module handle and `name` is a static NUL-terminated string.
    unsafe { GetProcAddress(module, name) }.ok_or_else(|| ConptyError::MissingExport {
        module: module_path.to_path_buf(),
        name: display,
    })
}

fn module_file_name(module: HMODULE) -> Result<PathBuf, ConptyError> {
    // 32,767 UTF-16 units is the longest path Windows can return.
    let mut buf = vec![0u16; 32_768];
    // SAFETY: `module` is a valid module handle and `buf` is writable for its whole length.
    let len = unsafe { GetModuleFileNameW(Some(module), &mut buf) } as usize;
    if len == 0 || len >= buf.len() {
        return Err(ConptyError::Os {
            op: "GetModuleFileNameW",
            source: windows::core::Error::from_thread(),
        });
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..len])))
}

/// Whether two paths name the same existing file, ignoring case and path spelling.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Encodes `s` as NUL-terminated UTF-16, rejecting interior NULs.
pub(crate) fn wide_nul(s: &std::ffi::OsStr) -> Result<Vec<u16>, ConptyError> {
    let mut wide: Vec<u16> = s.encode_wide().collect();
    if wide.contains(&0) {
        return Err(ConptyError::InvalidArgument("a path or argument contains a NUL character"));
    }
    wide.push(0);
    Ok(wide)
}
