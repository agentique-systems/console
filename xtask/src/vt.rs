//! `cargo xtask vt`: build the pinned libghostty-vt static library (spec §5.7, §13.5).
//!
//! The task downloads the pinned Zig toolchain and the pinned libghostty-vt source and
//! dependency tarballs into the developer cache, checks every file against the SHA-256 in
//! `crates/console-terminal/vt_pin.rs` before it is used, builds the library with
//! `zig build --system <deps>` (so Zig fetches nothing), and installs it with a stamp:
//!
//! ```text
//! <cache>/vt/dl/                         verified downloads (the Zig archive is removed after extraction)
//! <cache>/vt/zig-0.17.1-<os>-<arch>/     the Zig toolchain
//! <cache>/vt/src/, <cache>/vt/deps/      the extracted source and Zig packages
//! <cache>/vt/ghostty-vt-1.0.1-<target>/  lib/, include/ghostty/, console-vt.stamp
//! ```
//!
//! `<cache>` is `CONSOLE_DEV_CACHE`, else `%LOCALAPPDATA%\console-dev`, else
//! `$XDG_CACHE_HOME/console-dev`, else `$HOME/.cache/console-dev`. Nothing is written into
//! the repository or a cargo target directory. `cargo build` links what this task installed
//! and never downloads anything.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, bail, ensure};
use sha2::{Digest, Sha256};

// The pin is shared with the build script of console-terminal, which uses the parts this task
// does not (the link name, the override variable).
#[allow(dead_code, reason = "items used only by the console-terminal build script")]
#[path = "../../crates/console-terminal/vt_pin.rs"]
mod pin;

pub(crate) use pin::ZIG_VERSION;

/// Arguments for `cargo xtask vt`.
#[derive(clap::Args)]
pub struct Args {
    /// Rust target triple to build the library for. Default: the host's (MSVC on Windows,
    /// glibc on Linux).
    #[arg(long)]
    target: Option<String>,
    /// Print only the directory of the installed library on stdout (for scripts).
    #[arg(long)]
    print_dir: bool,
    /// Fetch and verify the pinned Zig toolchain only.
    #[arg(long)]
    zig_only: bool,
}

/// Runs `cargo xtask vt`.
pub fn run(args: Args) -> anyhow::Result<()> {
    let root = cache_root()?;
    let target = match args.target {
        Some(target) => target,
        None => host_target()?,
    };
    let zig_target = pin::zig_target(&target)
        .with_context(|| format!("libghostty-vt has no pinned build for target {target}"))?;
    let started = Instant::now();
    let zig = ensure_zig(&root)?;
    if args.zig_only {
        println!("Zig {} verified: {}", pin::ZIG_VERSION, zig.display());
        return Ok(());
    }

    let lib_dir = pin::lib_dir(&root, &target);
    if installed(&lib_dir, &target) {
        if args.print_dir {
            println!("{}", lib_dir.display());
        } else {
            println!(
                "libghostty-vt {} for {target} already built: {}",
                pin::GHOSTTY_VERSION,
                lib_dir.display()
            );
        }
        return Ok(());
    }

    let vt = pin::vt_root(&root);
    let source = ensure_extracted(&vt, &pin::SOURCE, "src")?;
    let deps = ensure_extracted(&vt, &pin::DEPS, "deps")?;
    let fetched = started.elapsed();
    let build_started = Instant::now();
    build(&zig, &source, &deps, &vt, &target, zig_target, &lib_dir)?;
    let built = build_started.elapsed();

    if args.print_dir {
        println!("{}", lib_dir.display());
    } else {
        println!(
            "libghostty-vt {} for {target} built in {:.1} s (downloads and extraction {:.1} s): {}",
            pin::GHOSTTY_VERSION,
            built.as_secs_f64(),
            fetched.as_secs_f64(),
            lib_dir.display()
        );
    }
    Ok(())
}

/// Whether the pinned Zig toolchain is installed, and where its executable is.
pub(crate) fn zig_status() -> anyhow::Result<Option<PathBuf>> {
    let root = cache_root()?;
    let download = host_zig()?;
    let (dir, exe) = zig_paths(&root, &download);
    Ok(stamped(&dir, download.sha256).then_some(exe))
}

/// Installs the pinned Zig toolchain if it is missing and returns its executable.
pub(crate) fn install_zig() -> anyhow::Result<PathBuf> {
    ensure_zig(&cache_root()?)
}

fn cache_root() -> anyhow::Result<PathBuf> {
    pin::cache_root(|name| std::env::var(name).ok()).with_context(|| {
        format!("none of {} is set; cannot place the developer cache", pin::CACHE_ENV.join(", "))
    })
}

/// The Rust target triple of the host, as the workspace builds it.
fn host_target() -> anyhow::Result<String> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    Ok(match os {
        "windows" => format!("{arch}-pc-windows-msvc"),
        "linux" => format!("{arch}-unknown-linux-gnu"),
        "macos" => format!("{arch}-apple-darwin"),
        _ => bail!("no libghostty-vt build for host {os}/{arch}"),
    })
}

fn host_zig() -> anyhow::Result<pin::Download> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    pin::zig_for(os, arch).with_context(|| format!("no pinned Zig for host {os}/{arch}"))
}

/// The directory the Zig archive is extracted into, and the executable inside it.
fn zig_paths(root: &Path, download: &pin::Download) -> (PathBuf, PathBuf) {
    let dir = pin::vt_root(root).join(format!(
        "zig-{}-{}-{}",
        pin::ZIG_VERSION,
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    let exe = dir.join(download.root).join(format!("zig{}", std::env::consts::EXE_SUFFIX));
    (dir, exe)
}

fn ensure_zig(root: &Path) -> anyhow::Result<PathBuf> {
    let download = host_zig()?;
    let (dir, exe) = zig_paths(root, &download);
    if !stamped(&dir, download.sha256) {
        let archive = fetch(&pin::vt_root(root), &download)?;
        extract_into(&archive, &dir, download.sha256)?;
        // The extracted tree is what is used from now on; the 100 MB archive is not kept.
        let _ = fs::remove_file(&archive);
    }
    ensure!(exe.is_file(), "the Zig archive did not contain {}", exe.display());
    Ok(exe)
}

/// Extracts a verified download below `<vt>/<name>/` unless it is there already, and returns
/// the archive's top-level directory.
fn ensure_extracted(vt: &Path, download: &pin::Download, name: &str) -> anyhow::Result<PathBuf> {
    let dir = vt.join(name);
    if !stamped(&dir, download.sha256) {
        let archive = fetch(vt, download)?;
        extract_into(&archive, &dir, download.sha256)?;
    }
    let top = dir.join(download.root);
    ensure!(top.is_dir(), "{} did not contain {}", download.file, download.root);
    Ok(top)
}

/// Name of the file that marks an extracted directory as complete; it holds the archive's
/// SHA-256.
const EXTRACTED_STAMP: &str = ".console-extracted";

fn stamped(dir: &Path, sha256: &str) -> bool {
    fs::read_to_string(dir.join(EXTRACTED_STAMP)).is_ok_and(|text| text.trim() == sha256)
}

/// Returns the verified download in `<vt>/dl/`, downloading it if it is missing or wrong.
fn fetch(vt: &Path, download: &pin::Download) -> anyhow::Result<PathBuf> {
    let dl = vt.join("dl");
    fs::create_dir_all(&dl).with_context(|| format!("cannot create {}", dl.display()))?;
    let path = dl.join(download.file);
    if path.is_file() && sha256_file(&path)? == download.sha256 {
        return Ok(path);
    }
    let partial = dl.join(format!("{}.partial-{}", download.file, std::process::id()));
    eprintln!("vt: downloading {}", download.url);
    let started = Instant::now();
    let result = curl(download.url, &partial).and_then(|()| {
        verify_sha256(&partial, download.sha256)
            .with_context(|| format!("{} is not the pinned file", download.url))
    });
    if let Err(error) = result {
        let _ = fs::remove_file(&partial);
        return Err(error);
    }
    fs::rename(&partial, &path).with_context(|| format!("cannot move to {}", path.display()))?;
    eprintln!("vt: verified {} ({:.1} s)", download.file, started.elapsed().as_secs_f64());
    Ok(path)
}

/// Extracts `archive` (verified again first) into `dir` through a staging directory, then
/// stamps it. A half-extracted tree is never stamped, so an interrupted run starts over.
fn extract_into(archive: &Path, dir: &Path, sha256: &str) -> anyhow::Result<()> {
    verify_sha256(archive, sha256)?;
    let parent = dir.parent().context("the extraction directory has no parent")?;
    let staging = Staging(parent.join(format!(".staging-{}", std::process::id())));
    let _ = fs::remove_dir_all(&staging.0);
    fs::create_dir_all(&staging.0)
        .with_context(|| format!("cannot create {}", staging.0.display()))?;
    let started = Instant::now();
    let status = Command::new(tar()?)
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(&staging.0)
        .status()
        .context("cannot run tar")?;
    ensure!(status.success(), "extracting {} failed ({status})", archive.display());
    fs::write(staging.0.join(EXTRACTED_STAMP), sha256)?;
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("cannot remove {}", dir.display()))?;
    }
    fs::rename(&staging.0, dir).with_context(|| format!("cannot move to {}", dir.display()))?;
    eprintln!(
        "vt: extracted {} ({:.1} s)",
        archive.file_name().unwrap_or_default().to_string_lossy(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

/// Whether `lib_dir` holds a library built from the pinned inputs for `target`.
fn installed(lib_dir: &Path, target: &str) -> bool {
    fs::read_to_string(lib_dir.join(pin::STAMP_FILE)).is_ok_and(|s| s == pin::stamp_text(target))
        && lib_dir.join("lib").join(pin::static_lib_file(target)).is_file()
        && lib_dir.join("include").join("ghostty").join("vt.h").is_file()
}

/// Runs `zig build` for `target` and installs the result in `lib_dir`.
fn build(
    zig: &Path,
    source: &Path,
    deps: &Path,
    vt: &Path,
    target: &str,
    zig_target: &str,
    lib_dir: &Path,
) -> anyhow::Result<()> {
    let work = Staging(vt.join(format!("build-{target}-{}", std::process::id())));
    let _ = fs::remove_dir_all(&work.0);
    let prefix = work.0.join("out");
    let read = |file: &str| fs::read_to_string(source.join(file)).map(|v| v.trim().to_owned());
    let version = read("VERSION").unwrap_or_else(|_| pin::GHOSTTY_VERSION.to_owned());

    let mut command = Command::new(zig);
    command
        .arg("build")
        .arg("-Demit-lib-vt")
        .arg("-Doptimize=ReleaseFast")
        .arg("-Dsimd=true")
        .arg(format!("-Dtarget={zig_target}"))
        .arg("-Dcpu=baseline")
        .arg(format!("-Dversion-string={version}"))
        .arg("-Demit-xcframework=false")
        .arg("-Demit-themes=false")
        .arg("--prefix")
        .arg(&prefix)
        .arg("--cache-dir")
        .arg(work.0.join("cache"))
        // Packages come from the verified deps tarball only; Zig fetches nothing.
        .arg("--system")
        .arg(deps)
        .env("ZIG_GLOBAL_CACHE_DIR", work.0.join("global"))
        .env("ZIG_LOCAL_CACHE_DIR", work.0.join("cache"))
        .current_dir(source);
    if let Ok(lib_version) = read("LIB_VERSION") {
        command.arg(format!("-Dlib-version-string={lib_version}"));
    }
    // Zig uses every core by default; under the build-slot wrapper it gets the slot's share.
    if let Some(jobs) = std::env::var("CARGO_BUILD_JOBS").ok().filter(|j| j.parse::<u16>().is_ok())
    {
        command.arg(format!("-j{jobs}"));
    }
    eprintln!("vt: zig build for {zig_target} in {}", source.display());
    let status = command.status().context("cannot run zig")?;
    ensure!(status.success(), "zig build failed ({status})");

    let lib = prefix.join("lib").join(pin::static_lib_file(target));
    ensure!(lib.is_file(), "zig build did not produce {}", lib.display());
    ensure!(
        prefix.join("include").join("ghostty").join("vt.h").is_file(),
        "zig build did not install the headers"
    );
    fs::write(prefix.join(pin::STAMP_FILE), pin::stamp_text(target))?;
    if lib_dir.exists() {
        fs::remove_dir_all(lib_dir)
            .with_context(|| format!("cannot remove {}", lib_dir.display()))?;
    }
    fs::rename(&prefix, lib_dir)
        .with_context(|| format!("cannot move to {}", lib_dir.display()))?;
    ensure!(installed(lib_dir, target), "the installed library failed verification");
    Ok(())
}

/// Removes a working directory when the task ends, however it ends.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Lowercase hex SHA-256 of a file.
fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let mut file =
        fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).with_context(|| format!("cannot read {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

fn verify_sha256(path: &Path, expected: &str) -> anyhow::Result<()> {
    let actual = sha256_file(path)?;
    ensure!(
        actual == expected,
        "SHA-256 mismatch for {}: expected {expected}, found {actual}",
        path.display()
    );
    Ok(())
}

/// `tar`: on Windows the bsdtar in System32 (it reads zip and tar.gz), addressed by absolute
/// path so that `PATH` (where Git puts a GNU tar) plays no part; elsewhere `tar` on `PATH`.
fn tar() -> anyhow::Result<PathBuf> {
    system_tool("tar")
}

fn system_tool(name: &str) -> anyhow::Result<PathBuf> {
    if std::env::consts::OS != "windows" {
        return Ok(PathBuf::from(name));
    }
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let tool = PathBuf::from(system_root).join("System32").join(format!("{name}.exe"));
    ensure!(tool.is_file(), "{} not found", tool.display());
    Ok(tool)
}

fn curl(url: &str, dest: &Path) -> anyhow::Result<()> {
    ensure!(url.starts_with("https://"), "refusing to download over anything but https: {url}");
    let status = Command::new(system_tool("curl")?)
        .args(["--fail", "--silent", "--show-error", "--location"])
        .args(["--proto", "=https", "--proto-redir", "=https", "--tlsv1.2"])
        .args(["--connect-timeout", "30", "--max-time", "900", "--retry", "2"])
        .arg("--output")
        .arg(dest)
        .arg(url)
        .status()
        .context("cannot run curl")?;
    ensure!(status.success(), "download failed ({status}): {url}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_sha256_hex(s: &str) -> bool {
        s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    #[test]
    fn every_pinned_download_is_https_with_a_sha256() {
        let zig = pin::ZIG.iter().map(|(_, _, download)| *download);
        for download in [pin::SOURCE, pin::DEPS].into_iter().chain(zig) {
            assert!(download.url.starts_with("https://"), "{download:?}");
            assert!(download.url.ends_with(download.file), "{download:?}");
            assert!(is_sha256_hex(download.sha256), "{download:?}");
            assert!(download.file.contains(download.root), "{download:?}");
        }
        assert!(pin::SOURCE.url.contains(pin::GHOSTTY_VERSION));
        for (_, _, download) in pin::ZIG {
            assert!(download.url.contains(pin::ZIG_VERSION), "{download:?}");
        }
    }

    #[test]
    fn the_spec_targets_have_a_zig_target_and_a_library_name() {
        for (target, lib) in [
            ("x86_64-pc-windows-msvc", "ghostty-vt-static.lib"),
            ("aarch64-pc-windows-msvc", "ghostty-vt-static.lib"),
            ("x86_64-unknown-linux-gnu", "libghostty-vt.a"),
            ("aarch64-unknown-linux-gnu", "libghostty-vt.a"),
            ("aarch64-apple-darwin", "libghostty-vt.a"),
            ("x86_64-apple-darwin", "libghostty-vt.a"),
        ] {
            assert!(pin::zig_target(target).is_some(), "{target}");
            assert_eq!(pin::static_lib_file(target), lib);
        }
        assert_eq!(pin::zig_target("riscv64gc-unknown-linux-gnu"), None);
    }

    #[test]
    fn the_cache_root_follows_the_variables_in_order() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string())
            }
        };
        let root = |pairs| pin::cache_root(env(pairs));
        assert_eq!(root(&[("CONSOLE_DEV_CACHE", "/c"), ("HOME", "/h")]), Some("/c".into()));
        assert_eq!(
            root(&[("CONSOLE_DEV_CACHE", ""), ("LOCALAPPDATA", "L")]),
            Some(Path::new("L").join("console-dev"))
        );
        assert_eq!(root(&[("XDG_CACHE_HOME", "/x")]), Some(Path::new("/x").join("console-dev")));
        assert_eq!(
            root(&[("HOME", "/h")]),
            Some(Path::new("/h").join(".cache").join("console-dev"))
        );
        assert_eq!(root(&[]), None);
    }

    #[test]
    fn a_library_without_the_exact_stamp_is_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let target = "x86_64-unknown-linux-gnu";
        fs::create_dir_all(dir.path().join("lib")).unwrap();
        fs::create_dir_all(dir.path().join("include/ghostty")).unwrap();
        fs::write(dir.path().join("lib/libghostty-vt.a"), b"!<arch>\n").unwrap();
        fs::write(dir.path().join("include/ghostty/vt.h"), b"").unwrap();
        assert!(!installed(dir.path(), target), "no stamp");
        fs::write(dir.path().join(pin::STAMP_FILE), pin::stamp_text("aarch64-apple-darwin"))
            .unwrap();
        assert!(!installed(dir.path(), target), "stamp of another target");
        fs::write(dir.path().join(pin::STAMP_FILE), pin::stamp_text(target)).unwrap();
        assert!(installed(dir.path(), target));
    }

    #[test]
    fn an_extracted_tree_counts_only_with_the_matching_stamp() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!stamped(dir.path(), pin::SOURCE.sha256));
        fs::write(dir.path().join(EXTRACTED_STAMP), pin::DEPS.sha256).unwrap();
        assert!(!stamped(dir.path(), pin::SOURCE.sha256));
        fs::write(dir.path().join(EXTRACTED_STAMP), pin::SOURCE.sha256).unwrap();
        assert!(stamped(dir.path(), pin::SOURCE.sha256));
    }

    #[test]
    fn a_wrong_archive_is_refused_before_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("x.tar.gz");
        fs::write(&archive, b"not the pinned archive").unwrap();
        let target = dir.path().join("out");
        let error = extract_into(&archive, &target, pin::SOURCE.sha256).unwrap_err();
        assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
        assert!(!target.exists());
    }

    #[test]
    fn downloads_must_use_https() {
        let dir = tempfile::tempdir().unwrap();
        let error = curl("http://example.invalid/x", &dir.path().join("x")).unwrap_err();
        assert!(error.to_string().contains("https"), "{error}");
    }
}
