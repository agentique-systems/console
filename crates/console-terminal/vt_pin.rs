//! The pinned libghostty-vt build (spec §5.7, §13.5).
//!
//! One file, read by two programs that must agree on every value:
//!
//! * `cargo xtask vt` downloads the pinned Zig toolchain and the pinned libghostty-vt source and
//!   dependency tarballs, checks each against its SHA-256 below, builds the static library, and
//!   installs it in [`lib_dir`] with a [`STAMP_FILE`] whose text is [`stamp_text`];
//! * the build script of `console-terminal` (feature `ghostty`) links the library from
//!   [`lib_dir`] and refuses one whose stamp does not match. It never touches the network.
//!
//! The file uses only `std`, so both can include it with `#[path]`.

use std::path::{Path, PathBuf};

/// libghostty-vt release (tag `vt-1.0.1`, commit `108cacb17ed8990840cd14abfce43d8ed8503ca1`).
pub const GHOSTTY_VERSION: &str = "1.0.1";

/// One file to download and verify.
#[derive(Clone, Copy, Debug)]
pub struct Download {
    /// File name in the download directory.
    pub file: &'static str,
    /// HTTPS URL.
    pub url: &'static str,
    /// Lowercase hex SHA-256 of the file.
    pub sha256: &'static str,
    /// Top-level directory inside the archive.
    pub root: &'static str,
}

/// The libghostty-vt source tarball. The SHA-256 is the one in the release's `SHA256SUMS`
/// (`https://release.files.ghostty.org/libghostty-vt/1.0.1/SHA256SUMS`, read 2026-11-15).
pub const SOURCE: Download = Download {
    file: "libghostty-vt-1.0.1.tar.gz",
    url: "https://release.files.ghostty.org/libghostty-vt/1.0.1/libghostty-vt-1.0.1.tar.gz",
    sha256: "333dfce97641ef9b536bb9e08907ad86abaaada50e8f7417b70d9284adef37aa",
    root: "libghostty-vt-1.0.1",
};

/// The Zig packages the source needs, as published with the release, so that `zig build`
/// resolves them offline with `--system` and fetches nothing. SHA-256 from the same
/// `SHA256SUMS`.
pub const DEPS: Download = Download {
    file: "libghostty-vt-1.0.1-deps.tar.gz",
    url: "https://release.files.ghostty.org/libghostty-vt/1.0.1/libghostty-vt-1.0.1-deps.tar.gz",
    sha256: "91a4e10960a52bf5bf4b15aa2a2cddaff8a89d6cd903d3055bda4fd17de3356d",
    root: "libghostty-vt-1.0.1-deps",
};

/// Zig release the library is built with.
pub const ZIG_VERSION: &str = "0.17.1";

/// Zig 0.17.1 for each development host, from `https://ziglang.org/download/index.json`
/// (read 2026-11-15): `(std::env::consts::OS, std::env::consts::ARCH, download)`.
pub const ZIG: &[(&str, &str, Download)] = &[
    (
        "windows",
        "x86_64",
        Download {
            file: "zig-x86_64-windows-0.17.1.zip",
            url: "https://ziglang.org/download/0.17.1/zig-x86_64-windows-0.17.1.zip",
            sha256: "b03f477a1943673e02aca0f570e8030dffd536ce1f45cbc4d3326ec31159562e",
            root: "zig-x86_64-windows-0.17.1",
        },
    ),
    (
        "windows",
        "aarch64",
        Download {
            file: "zig-aarch64-windows-0.17.1.zip",
            url: "https://ziglang.org/download/0.17.1/zig-aarch64-windows-0.17.1.zip",
            sha256: "4789895bdb1e312a2ea73b2a7c0a0cc8d2ab62ba6976e834a7c54cf443377c15",
            root: "zig-aarch64-windows-0.17.1",
        },
    ),
    (
        "linux",
        "x86_64",
        Download {
            file: "zig-x86_64-linux-0.17.1.tar.xz",
            url: "https://ziglang.org/download/0.17.1/zig-x86_64-linux-0.17.1.tar.xz",
            sha256: "3581863e3cbcfd0fce0efc682ce7e9e93da96668a977791d356a26d2a7e9b17a",
            root: "zig-x86_64-linux-0.17.1",
        },
    ),
    (
        "linux",
        "aarch64",
        Download {
            file: "zig-aarch64-linux-0.17.1.tar.xz",
            url: "https://ziglang.org/download/0.17.1/zig-aarch64-linux-0.17.1.tar.xz",
            sha256: "a1546d5646eb184437918d6635ca6b762a0e889eac09cef720ee7a1ed3fe7795",
            root: "zig-aarch64-linux-0.17.1",
        },
    ),
    (
        "macos",
        "x86_64",
        Download {
            file: "zig-x86_64-macos-0.17.1.tar.xz",
            url: "https://ziglang.org/download/0.17.1/zig-x86_64-macos-0.17.1.tar.xz",
            sha256: "9af07b20319fbd0c92ee46ad23e81d6a782b1aaea2cfb8dcbff35f1d2c7ddbb7",
            root: "zig-x86_64-macos-0.17.1",
        },
    ),
    (
        "macos",
        "aarch64",
        Download {
            file: "zig-aarch64-macos-0.17.1.tar.xz",
            url: "https://ziglang.org/download/0.17.1/zig-aarch64-macos-0.17.1.tar.xz",
            sha256: "75f1bc7a1e9852f17ec9a0c1895f767c4ec56d46bc8a834920eece1d0359dd8d",
            root: "zig-aarch64-macos-0.17.1",
        },
    ),
];

/// Name of the stamp file next to an installed library.
pub const STAMP_FILE: &str = "console-vt.stamp";

/// Environment variable that names a directory holding an installed library (with its stamp),
/// instead of the cache. For CI and remote builds that build it elsewhere.
pub const LIB_DIR_ENV: &str = "CONSOLE_VT_LIB_DIR";

/// Environment variables that decide the cache root, in priority order (see [`cache_root`]).
pub const CACHE_ENV: &[&str] = &["CONSOLE_DEV_CACHE", "LOCALAPPDATA", "XDG_CACHE_HOME", "HOME"];

/// The Zig download for a host (`std::env::consts::{OS, ARCH}`).
pub fn zig_for(os: &str, arch: &str) -> Option<Download> {
    ZIG.iter().find(|(o, a, _)| *o == os && *a == arch).map(|(_, _, download)| *download)
}

/// The Zig target triple for a Rust target triple, for the targets of spec §13.5.
pub fn zig_target(rust_target: &str) -> Option<&'static str> {
    Some(match rust_target {
        "x86_64-pc-windows-msvc" => "x86_64-windows-msvc",
        "aarch64-pc-windows-msvc" => "aarch64-windows-msvc",
        "x86_64-unknown-linux-gnu" => "x86_64-linux-gnu",
        "aarch64-unknown-linux-gnu" => "aarch64-linux-gnu",
        "x86_64-unknown-linux-musl" => "x86_64-linux-musl",
        "aarch64-unknown-linux-musl" => "aarch64-linux-musl",
        "x86_64-apple-darwin" => "x86_64-macos",
        "aarch64-apple-darwin" => "aarch64-macos",
        _ => return None,
    })
}

/// File name of the static library that `zig build` installs for a Rust target. On Windows
/// `ghostty-vt.lib` is the import library of the DLL; the static one has its own name.
pub fn static_lib_file(rust_target: &str) -> &'static str {
    if rust_target.contains("windows") { "ghostty-vt-static.lib" } else { "libghostty-vt.a" }
}

/// Name for `cargo:rustc-link-lib=static=<name>` of [`static_lib_file`].
pub fn static_lib_name(rust_target: &str) -> &'static str {
    if rust_target.contains("windows") { "ghostty-vt-static" } else { "ghostty-vt" }
}

/// Developer cache root, from the first variable of [`CACHE_ENV`] that is set and not empty:
/// `CONSOLE_DEV_CACHE` itself; `%LOCALAPPDATA%\console-dev` (Windows, the same root as the
/// ConPTY cache); `$XDG_CACHE_HOME/console-dev`; `$HOME/.cache/console-dev`.
pub fn cache_root(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| var(name).filter(|value| !value.is_empty());
    if let Some(dir) = set("CONSOLE_DEV_CACHE") {
        return Some(PathBuf::from(dir));
    }
    if let Some(dir) = set("LOCALAPPDATA") {
        return Some(PathBuf::from(dir).join("console-dev"));
    }
    if let Some(dir) = set("XDG_CACHE_HOME") {
        return Some(PathBuf::from(dir).join("console-dev"));
    }
    set("HOME").map(|home| PathBuf::from(home).join(".cache").join("console-dev"))
}

/// Everything `cargo xtask vt` keeps, below the cache root.
pub fn vt_root(cache_root: &Path) -> PathBuf {
    cache_root.join("vt")
}

/// Where the installed library for `rust_target` lives: `lib/<static lib>`, `include/ghostty/`,
/// and [`STAMP_FILE`].
pub fn lib_dir(cache_root: &Path, rust_target: &str) -> PathBuf {
    vt_root(cache_root).join(format!("ghostty-vt-{GHOSTTY_VERSION}-{rust_target}"))
}

/// The exact text of the stamp of a library built from the pinned inputs for `rust_target`.
/// A library with any other stamp was built from something else and is not linked.
pub fn stamp_text(rust_target: &str) -> String {
    format!(
        "libghostty-vt {GHOSTTY_VERSION}\nsource sha256 {}\ndeps sha256 {}\nzig {ZIG_VERSION}\ntarget {rust_target}\noptimize ReleaseFast\n",
        SOURCE.sha256, DEPS.sha256
    )
}
