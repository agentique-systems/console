//! The pinned side-by-side ConPTY build (spec §5.3 MUST 1, §13.2 "Supply chain", ADR-015).
//!
//! This module is the single source of truth for *which* `conpty.dll` + `OpenConsole.exe`
//! pair Console uses. `cargo xtask conpty` downloads exactly this package and verifies these
//! hashes; the tests refuse to treat any other pair as "the pinned build".
//!
//! The module is platform-neutral (constants and path arithmetic only) so that `xtask` can use
//! it on every host.

use std::path::{Path, PathBuf};

/// NuGet package id of the ConPTY redistributable published by the Windows Terminal project.
pub const NUGET_PACKAGE: &str = "Microsoft.Windows.Console.ConPTY";

/// Pinned package version (ADR-015).
pub const VERSION: &str = "1.25.261109001";

/// Download URL of the pinned package (NuGet v3 flat container; a static, immutable blob).
pub const NUPKG_URL: &str = "https://api.nuget.org/v3-flatcontainer/microsoft.windows.console.conpty/1.25.261109001/microsoft.windows.console.conpty.1.25.261109001.nupkg";

/// SHA-256 of the pinned `.nupkg` (lowercase hex).
pub const NUPKG_SHA256: &str = "3d77f535df848e44225c2a8912ac844fecb23f3057732b639f3034b587496f09";

/// File name of the ConPTY client library.
pub const DLL_NAME: &str = "conpty.dll";

/// File name of the console host that `conpty.dll` starts. The two are a matched pair
/// (spec §5.3) and are always installed in the same directory.
pub const HOST_NAME: &str = "OpenConsole.exe";

/// What the pinned console host writes to a session's output when the session starts, before
/// any byte of the child: XTWINOPS 1 (de-iconify), a DA1 query, focus reporting on, and
/// win32-input-mode on (measured in WP M0-04, ADR-015).
///
/// This is transport noise (spec §5.3 "ConPTY caveat" MUST 3). `console_pty::PtyReader` removes
/// exactly one leading copy of it from the stream and hands it out separately. It belongs to
/// the pinned version: a new pin must re-measure it (`passthrough::startup::pinned`).
pub const STARTUP_NOISE: &[u8] = b"\x1b[1t\x1b[c\x1b[?1004h\x1b[?9001h";

/// The pinned pair for one CPU architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchFiles {
    /// Directory name used in Console's cache and install layout (`x64`, `arm64`).
    pub arch: &'static str,
    /// Path of `conpty.dll` inside the `.nupkg` (a zip archive).
    pub dll_member: &'static str,
    /// Path of `OpenConsole.exe` inside the `.nupkg`.
    pub host_member: &'static str,
    /// SHA-256 of `conpty.dll` (lowercase hex).
    pub dll_sha256: &'static str,
    /// SHA-256 of `OpenConsole.exe` (lowercase hex).
    pub host_sha256: &'static str,
}

/// The pinned pair for x86-64.
pub const X64: ArchFiles = ArchFiles {
    arch: "x64",
    dll_member: "runtimes/win-x64/native/conpty.dll",
    host_member: "build/native/runtimes/x64/OpenConsole.exe",
    dll_sha256: "e971856f89748dc3b458125e9afdd79b5e9574a7c937676116d3cbbd3b71f492",
    host_sha256: "b17e48b07ef153b420f0a6e178bacd31fb4c3390e21ae746586213fc0719a775",
};

/// The pinned pair for ARM64.
pub const ARM64: ArchFiles = ArchFiles {
    arch: "arm64",
    dll_member: "runtimes/win-arm64/native/conpty.dll",
    host_member: "build/native/runtimes/arm64/OpenConsole.exe",
    dll_sha256: "3608cef830a1c4fbbf3981594ad3f64ebe2df6db98fe43a48a4ca7d2875d8959",
    host_sha256: "c04334f450b5731930b63a28ac4da8a058367242dbcf2fb9b323ea25e5a23252",
};

/// Returns the pinned pair for a Rust architecture name (`std::env::consts::ARCH`), or `None`
/// when Console has no pinned ConPTY for it (spec §11: Windows x64 and ARM64 are supported).
pub fn for_rust_arch(rust_arch: &str) -> Option<&'static ArchFiles> {
    match rust_arch {
        "x86_64" => Some(&X64),
        "aarch64" => Some(&ARM64),
        _ => None,
    }
}

/// Returns the pinned pair for the architecture this code was compiled for.
pub fn for_host() -> Option<&'static ArchFiles> {
    for_rust_arch(std::env::consts::ARCH)
}

/// Returns the directory that holds the pinned pair below a cache or install root:
/// `<root>/conpty/<version>/<arch>`. The version is part of the path so that an upgrade never
/// replaces files a running process has loaded (spec §6.7).
pub fn dir_under(root: &Path, files: &ArchFiles) -> PathBuf {
    root.join("conpty").join(VERSION).join(files.arch)
}

/// Returns the per-user developer cache root shared by every worktree: `$CONSOLE_DEV_CACHE`
/// if set, else `%LOCALAPPDATA%\console-dev` (the same root `scripts/cargo-slot.ps1` uses).
/// It is outside the repository and outside every target directory. Returns `None` when
/// neither variable is set, which is the normal case on non-Windows hosts.
pub fn dev_cache_root() -> Option<PathBuf> {
    cache_root_from(std::env::var_os("CONSOLE_DEV_CACHE"), std::env::var_os("LOCALAPPDATA"))
}

fn cache_root_from(
    override_dir: Option<std::ffi::OsString>,
    local_app_data: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(dir) = override_dir.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    local_app_data.filter(|v| !v.is_empty()).map(|v| PathBuf::from(v).join("console-dev"))
}

/// Returns the developer cache directory of the pinned pair for this architecture, where
/// `cargo xtask conpty` puts it. The directory may not exist yet.
pub fn dev_dir() -> Option<PathBuf> {
    Some(dir_under(&dev_cache_root()?, for_host()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_sha256_hex(s: &str) -> bool {
        s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    #[test]
    fn hashes_are_lowercase_sha256_hex() {
        for h in
            [NUPKG_SHA256, X64.dll_sha256, X64.host_sha256, ARM64.dll_sha256, ARM64.host_sha256]
        {
            assert!(is_sha256_hex(h), "{h}");
        }
    }

    #[test]
    fn url_names_the_pinned_version_and_uses_https() {
        assert!(NUPKG_URL.starts_with("https://"));
        assert_eq!(NUPKG_URL.matches(VERSION).count(), 2);
        assert!(NUPKG_URL.contains(&NUGET_PACKAGE.to_ascii_lowercase()));
    }

    #[test]
    fn archive_members_name_the_pair() {
        for files in [&X64, &ARM64] {
            assert!(files.dll_member.ends_with(DLL_NAME));
            assert!(files.host_member.ends_with(HOST_NAME));
            assert!(files.dll_member.contains(files.arch));
            assert!(files.host_member.contains(files.arch));
        }
    }

    #[test]
    fn arch_mapping() {
        assert_eq!(for_rust_arch("x86_64"), Some(&X64));
        assert_eq!(for_rust_arch("aarch64"), Some(&ARM64));
        assert_eq!(for_rust_arch("x86"), None);
        assert_eq!(for_rust_arch("riscv64"), None);
    }

    #[test]
    fn dir_is_versioned_and_per_arch() {
        let dir = dir_under(Path::new("root"), &X64);
        assert_eq!(dir, Path::new("root").join("conpty").join(VERSION).join("x64"));
    }

    #[test]
    fn cache_root_prefers_the_override() {
        assert_eq!(
            cache_root_from(Some("D:/c".into()), Some("C:/l".into())),
            Some(PathBuf::from("D:/c"))
        );
        assert_eq!(
            cache_root_from(Some("".into()), Some("C:/l".into())),
            Some(PathBuf::from("C:/l").join("console-dev"))
        );
        assert_eq!(cache_root_from(None, None), None);
        assert_eq!(cache_root_from(None, Some("".into())), None);
    }
}
