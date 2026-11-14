//! `cargo xtask conpty`: fetch and verify the pinned side-by-side ConPTY build
//! (spec §5.3 MUST 1, §13.2 "Supply chain", ADR-015). Implemented by WP M0-04.
//!
//! The pin itself (version, URL, SHA-256 values) lives in `console_pty::pin`. This task
//! downloads the pinned NuGet package with the `curl.exe` that ships with Windows, checks its
//! SHA-256, extracts `conpty.dll` and `OpenConsole.exe` for the host architecture with the
//! system `tar.exe`, checks their SHA-256 too, and installs them in a per-user cache directory
//! outside the repository and every target directory:
//!
//! ```text
//! %LOCALAPPDATA%\console-dev\conpty\<version>\<arch>\{conpty.dll, OpenConsole.exe}
//! ```
//!
//! All worktrees share that directory. Nothing is ever written inside the repository.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail, ensure};
use console_pty::pin::{self, ArchFiles};
use sha2::{Digest, Sha256};

/// Arguments for `cargo xtask conpty`.
#[derive(clap::Args)]
pub struct Args {
    /// Print only the directory that holds the verified pair on stdout (for scripts).
    /// The pair is still fetched first if it is missing.
    #[arg(long)]
    print_dir: bool,
}

/// Runs `cargo xtask conpty`.
pub fn run(args: Args) -> anyhow::Result<()> {
    if std::env::consts::OS != "windows" {
        println!(
            "cargo xtask conpty: ConPTY is only used on Windows; nothing is needed on {}.",
            std::env::consts::OS
        );
        return Ok(());
    }
    let files = pin::for_host().with_context(|| {
        format!("no pinned ConPTY build for architecture {}", std::env::consts::ARCH)
    })?;
    let root = pin::dev_cache_root()
        .context("neither CONSOLE_DEV_CACHE nor LOCALAPPDATA is set; cannot place the cache")?;
    let dir = pin::dir_under(&root, files);

    let already_present = pair_is_valid(&dir, files)?;
    if !already_present {
        eprintln!("fetching {} {} ({})", pin::NUGET_PACKAGE, pin::VERSION, files.arch);
        fetch_and_install(&dir, files)?;
    }

    if args.print_dir {
        println!("{}", dir.display());
    } else {
        let state = if already_present { "already present" } else { "installed" };
        println!(
            "ConPTY {} ({}) {state} and verified: {}",
            pin::VERSION,
            files.arch,
            dir.display()
        );
    }
    Ok(())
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

/// Fails unless `path` has the expected SHA-256.
fn verify_sha256(path: &Path, expected: &str) -> anyhow::Result<()> {
    let actual = sha256_file(path)?;
    ensure!(
        actual == expected,
        "SHA-256 mismatch for {}: expected {expected}, found {actual}",
        path.display()
    );
    Ok(())
}

/// Whether `dir` already holds exactly the pinned pair.
fn pair_is_valid(dir: &Path, files: &ArchFiles) -> anyhow::Result<bool> {
    for (name, expected) in [(pin::DLL_NAME, files.dll_sha256), (pin::HOST_NAME, files.host_sha256)]
    {
        let path = dir.join(name);
        if !path.is_file() || sha256_file(&path)? != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Removes the staging directory when the task ends, however it ends.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fetch_and_install(dir: &Path, files: &ArchFiles) -> anyhow::Result<()> {
    let version_dir = dir.parent().context("the cache directory has no parent")?;
    let staging = Staging(version_dir.join(format!(".staging-{}", std::process::id())));
    let _ = fs::remove_dir_all(&staging.0);
    fs::create_dir_all(&staging.0)
        .with_context(|| format!("cannot create {}", staging.0.display()))?;

    let nupkg = staging.0.join("conpty.nupkg");
    download(pin::NUPKG_URL, &nupkg)?;
    verify_sha256(&nupkg, pin::NUPKG_SHA256)
        .context("the downloaded package is not the pinned one")?;

    let extracted = staging.0.join("x");
    fs::create_dir_all(&extracted)?;
    extract(&nupkg, &[files.dll_member, files.host_member], &extracted)?;
    install_pair(&extracted.join(files.dll_member), &extracted.join(files.host_member), dir, files)
}

/// Verifies the two extracted files and moves them into `dir`. Nothing is installed unless
/// both match the pin; a file that is already correct in `dir` is left alone (it may be loaded
/// by a running process).
fn install_pair(dll: &Path, host: &Path, dir: &Path, files: &ArchFiles) -> anyhow::Result<()> {
    verify_sha256(dll, files.dll_sha256)?;
    verify_sha256(host, files.host_sha256)?;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    for (source, name, expected) in
        [(dll, pin::DLL_NAME, files.dll_sha256), (host, pin::HOST_NAME, files.host_sha256)]
    {
        let dest = dir.join(name);
        if dest.is_file() && sha256_file(&dest)? == expected {
            continue;
        }
        // Copy next to the destination, then rename: a reader never sees a partial file.
        let partial = dir.join(format!("{name}.partial-{}", std::process::id()));
        fs::copy(source, &partial).with_context(|| {
            format!("cannot copy {} to {}", source.display(), partial.display())
        })?;
        fs::rename(&partial, &dest).with_context(|| {
            let _ = fs::remove_file(&partial);
            format!("cannot replace {}", dest.display())
        })?;
    }
    ensure!(
        pair_is_valid(dir, files)?,
        "the installed pair in {} failed verification",
        dir.display()
    );
    Ok(())
}

/// A tool that ships with Windows, addressed by absolute path so that `PATH` (where Git puts
/// a GNU `tar` that cannot read zip archives) plays no part.
fn system_tool(name: &str) -> anyhow::Result<PathBuf> {
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let tool = PathBuf::from(system_root).join("System32").join(name);
    ensure!(
        tool.is_file(),
        "{} not found (it ships with Windows 10 1803 and later)",
        tool.display()
    );
    Ok(tool)
}

fn download(url: &str, dest: &Path) -> anyhow::Result<()> {
    ensure!(url.starts_with("https://"), "refusing to download over anything but https: {url}");
    let status = Command::new(system_tool("curl.exe")?)
        .args(["--fail", "--silent", "--show-error", "--location"])
        .args(["--proto", "=https", "--proto-redir", "=https", "--tlsv1.2"])
        .args(["--connect-timeout", "30", "--max-time", "600", "--retry", "2"])
        .arg("--output")
        .arg(dest)
        .arg(url)
        .status()
        .context("cannot run curl.exe")?;
    if !status.success() {
        bail!(
            "download failed ({status}): {url}\nIf this machine is offline, run the task again later; nothing was installed."
        );
    }
    Ok(())
}

/// Extracts the named members of a zip archive with the system `tar.exe` (bsdtar).
fn extract(archive: &Path, members: &[&str], dest: &Path) -> anyhow::Result<()> {
    let status = Command::new(system_tool("tar.exe")?)
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .args(members)
        .status()
        .context("cannot run tar.exe")?;
    ensure!(status.success(), "extracting {} failed ({status})", archive.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SHA-256 of the three bytes "abc" (FIPS 180-2 test vector).
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn fake(dll_sha256: &'static str, host_sha256: &'static str) -> ArchFiles {
        ArchFiles { arch: "x64", dll_member: "d", host_member: "h", dll_sha256, host_sha256 }
    }

    #[test]
    fn sha256_matches_the_standard_test_vector() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc");
        fs::write(&path, b"abc").unwrap();
        assert_eq!(sha256_file(&path).unwrap(), ABC);
        verify_sha256(&path, ABC).unwrap();
    }

    #[test]
    fn a_wrong_hash_is_reported_with_both_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc");
        fs::write(&path, b"abd").unwrap();
        let error = verify_sha256(&path, ABC).unwrap_err().to_string();
        assert!(error.contains("SHA-256 mismatch"), "{error}");
        assert!(error.contains(ABC), "{error}");
    }

    #[test]
    fn a_pair_is_valid_only_when_both_files_match() {
        let dir = tempfile::tempdir().unwrap();
        let files = fake(ABC, ABC);
        assert!(!pair_is_valid(dir.path(), &files).unwrap(), "empty directory");
        fs::write(dir.path().join(pin::DLL_NAME), b"abc").unwrap();
        assert!(!pair_is_valid(dir.path(), &files).unwrap(), "host missing");
        fs::write(dir.path().join(pin::HOST_NAME), b"tampered").unwrap();
        assert!(!pair_is_valid(dir.path(), &files).unwrap(), "host has the wrong hash");
        fs::write(dir.path().join(pin::HOST_NAME), b"abc").unwrap();
        assert!(pair_is_valid(dir.path(), &files).unwrap());
    }

    #[test]
    fn install_refuses_files_that_do_not_match_the_pin() {
        let src = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let target = dest.path().join("x64");
        let (dll, host) = (src.path().join("d"), src.path().join("h"));
        fs::write(&dll, b"abc").unwrap();
        fs::write(&host, b"not the pinned host").unwrap();
        let error = install_pair(&dll, &host, &target, &fake(ABC, ABC)).unwrap_err().to_string();
        assert!(error.contains("SHA-256 mismatch"), "{error}");
        assert!(!target.exists(), "nothing may be installed when verification fails");
    }

    #[test]
    fn install_is_idempotent_and_repairs_a_damaged_file() {
        let src = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let target = dest.path().join("x64");
        let (dll, host) = (src.path().join("d"), src.path().join("h"));
        fs::write(&dll, b"abc").unwrap();
        fs::write(&host, b"abc").unwrap();
        let files = fake(ABC, ABC);
        install_pair(&dll, &host, &target, &files).unwrap();
        install_pair(&dll, &host, &target, &files).unwrap();
        assert!(pair_is_valid(&target, &files).unwrap());

        fs::write(target.join(pin::HOST_NAME), b"damaged").unwrap();
        assert!(!pair_is_valid(&target, &files).unwrap());
        install_pair(&dll, &host, &target, &files).unwrap();
        assert!(pair_is_valid(&target, &files).unwrap());
        let leftovers: Vec<_> = fs::read_dir(&target)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != pin::DLL_NAME && name != pin::HOST_NAME)
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn downloads_must_use_https() {
        let dir = tempfile::tempdir().unwrap();
        let error = download("http://example.invalid/x", &dir.path().join("x")).unwrap_err();
        assert!(error.to_string().contains("https"), "{error}");
    }

    #[test]
    fn the_real_pin_is_what_this_task_checks() {
        // Guards against the task and the pin drifting apart: the constants used above are the
        // ones in console-pty, and the host architecture of a Windows build has a pinned pair.
        assert!(pin::NUPKG_URL.contains(pin::VERSION));
        if std::env::consts::OS == "windows" {
            assert!(pin::for_host().is_some());
        }
    }
}
