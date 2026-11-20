//! Pinned tools for the representative configurations (spec §19.2 Spike K: prompt themes,
//! frameworks, a PowerShell on Linux), fetched **only on a disposable EC2 builder** that says
//! so with `CK_REMOTE_BUILDER=1` (passed as `--config env.CK_REMOTE_BUILDER='1'` to
//! `xtask remote run`). Everywhere else the tests that need them print `SKIP`: nothing is
//! downloaded on a developer's machine.
//!
//! Every file is pinned by version and SHA-256 (a git checkout by its commit), downloaded with
//! the system's `curl` into a cache under the temporary directory, checked, and unpacked into
//! a directory of its own that appears under its final name only when complete (concurrent
//! test processes each stage their own copy; the first rename wins). Versions are at least
//! two weeks old when pinned.

use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

/// Whether this is a disposable builder on which tests may fetch pinned tools.
pub fn builder() -> bool {
    std::env::var_os("CK_REMOTE_BUILDER").is_some_and(|value| value == "1")
}

/// Whether this is a builder's test job, for a test whose text must never run on a developer's
/// machine: [`builder`] alone is one setting away, so the job must also have the builder's
/// developer cache (`CONSOLE_DEV_CACHE`, which every job sets) and run under the builder's
/// runner account (`console-runner` on Windows, `runner` on Linux), which no developer machine
/// has.
pub fn builder_job() -> bool {
    let (variable, account) = if std::env::consts::OS == "windows" {
        ("USERNAME", "console-runner")
    } else {
        ("USER", "runner")
    };
    builder()
        && std::env::var_os("CONSOLE_DEV_CACHE").is_some_and(|dir| !dir.is_empty())
        && std::env::var_os(variable).is_some_and(|name| name.eq_ignore_ascii_case(account))
}

/// How a pinned download becomes a directory.
enum Form {
    /// A single file, saved under this name (made executable with `chmod +x` on POSIX).
    File(&'static str),
    /// A `.tar.gz` archive, unpacked.
    TarGz,
    /// A git repository, checked out at this commit.
    Git(&'static str),
}

/// One pinned tool.
struct Pinned {
    /// Directory name in the cache (with the version in it).
    name: &'static str,
    url: &'static str,
    /// SHA-256 of the download (lower-case hex); empty for [`Form::Git`].
    sha256: &'static str,
    form: Form,
}

/// PowerShell 7.6.9 (2026-10-25), the release's own SHA-256 digests.
const PWSH_ARM64: Pinned = Pinned {
    name: "pwsh-7.6.9-linux-arm64",
    url: "https://github.com/PowerShell/PowerShell/releases/download/v7.6.9/powershell-7.6.9-linux-arm64.tar.gz",
    sha256: "02eb9991af447c7e7fe881acde195961afd397c40b8eb1c2b3856b84ec2d85f2",
    form: Form::TarGz,
};
const PWSH_X64: Pinned = Pinned {
    name: "pwsh-7.6.9-linux-x64",
    url: "https://github.com/PowerShell/PowerShell/releases/download/v7.6.9/powershell-7.6.9-linux-x64.tar.gz",
    sha256: "1da6d6d6035d651f20e70ddee7c4c15ac6ab8b9fb40ee92240d91263f28a884b",
    form: Form::TarGz,
};
/// starship 1.27.0 (2026-10-17).
const STARSHIP_ARM64: Pinned = Pinned {
    name: "starship-1.27.0-aarch64-musl",
    url: "https://github.com/starship/starship/releases/download/v1.27.0/starship-aarch64-unknown-linux-musl.tar.gz",
    sha256: "341f5cbf24699fa0b27ec88965ad25f862ea09e15d35a543fd6ffdff1d2aa00d",
    form: Form::TarGz,
};
const STARSHIP_X64: Pinned = Pinned {
    name: "starship-1.27.0-x86_64-musl",
    url: "https://github.com/starship/starship/releases/download/v1.27.0/starship-x86_64-unknown-linux-musl.tar.gz",
    sha256: "10c8eb4cb3b761d9bf59ea828444c2dab36c900b7d69a69e08814b286969df89",
    form: Form::TarGz,
};
/// bash-preexec 0.7.0 (2026-08-24), at the tag's commit.
const BASH_PREEXEC: Pinned = Pinned {
    name: "bash-preexec-0.7.0",
    url: "https://raw.githubusercontent.com/rcaloras/bash-preexec/d866eeefdb8dfce075cbd4e37dc73c4deb4b0bd2/bash-preexec.sh",
    sha256: "33de4e70ee84981d46e7d8a0e3105f1dd9affc9c4178594446cd96e7ef3b2752",
    form: Form::File("bash-preexec.sh"),
};
/// oh-my-zsh at master of 2026-10-27.
const OH_MY_ZSH: Pinned = Pinned {
    name: "oh-my-zsh-17a2b4c3",
    url: "https://github.com/ohmyzsh/ohmyzsh.git",
    sha256: "",
    form: Form::Git("17a2b4c3a5855524ad4772a17ada0dc474e2fdf3"),
};
/// oh-my-posh 31.9.1 (2026-10-20), Windows x64.
const OH_MY_POSH: Pinned = Pinned {
    name: "oh-my-posh-31.9.1-windows-amd64",
    url: "https://github.com/JanDeDobbeleer/oh-my-posh/releases/download/v31.9.1/posh-windows-amd64.exe",
    sha256: "c2b34d2e8d9db243172170ce4adb70b0bd1476d29d355bc783cfa886724eb27e",
    form: Form::File("oh-my-posh.exe"),
};

fn arm64() -> bool {
    std::env::consts::ARCH == "aarch64"
}

/// `pwsh` of the pinned PowerShell for Linux.
pub fn pwsh() -> Option<PathBuf> {
    let dir = fetch(if arm64() { &PWSH_ARM64 } else { &PWSH_X64 })?;
    Some(dir.join("pwsh"))
}

/// The pinned `starship` for Linux.
pub fn starship() -> Option<PathBuf> {
    let dir = fetch(if arm64() { &STARSHIP_ARM64 } else { &STARSHIP_X64 })?;
    Some(dir.join("starship"))
}

/// The pinned `bash-preexec.sh`.
pub fn bash_preexec() -> Option<PathBuf> {
    Some(fetch(&BASH_PREEXEC)?.join("bash-preexec.sh"))
}

/// The pinned oh-my-zsh checkout.
pub fn oh_my_zsh() -> Option<PathBuf> {
    fetch(&OH_MY_ZSH)
}

/// The pinned `oh-my-posh.exe` (Windows x64).
pub fn oh_my_posh() -> Option<PathBuf> {
    Some(fetch(&OH_MY_POSH)?.join("oh-my-posh.exe"))
}

/// Whether ICU is installed (Linux), which .NET needs unless told to run without it.
pub fn has_icu() -> bool {
    ["/usr/lib/aarch64-linux-gnu", "/usr/lib/x86_64-linux-gnu", "/usr/lib64", "/usr/lib"]
        .iter()
        .any(|dir| {
            std::fs::read_dir(dir).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy().starts_with("libicuuc.so"))
            })
        })
}

/// The directory of `tool`, fetched and checked if it is not in the cache yet. Prints why and
/// returns `None` when that fails (the calling test then skips).
fn fetch(tool: &Pinned) -> Option<PathBuf> {
    if !builder() {
        eprintln!("SKIP: {} is fetched only on a builder (CK_REMOTE_BUILDER=1)", tool.name);
        return None;
    }
    match fetch_into(tool) {
        Ok(dir) => Some(dir),
        Err(why) => {
            eprintln!("SKIP: {} could not be fetched: {why}", tool.name);
            None
        }
    }
}

fn fetch_into(tool: &Pinned) -> Result<PathBuf, String> {
    let root = std::env::temp_dir().join("ck-tools");
    std::fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
    let dest = root.join(tool.name);
    if dest.join(".ck-complete").is_file() {
        return Ok(dest);
    }
    let unique = format!(
        "{}-{}-{}",
        tool.name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    );
    let stage = root.join(format!("stage-{unique}"));
    let download = root.join(format!("download-{unique}"));
    let result = stage_tool(tool, &stage, &download);
    let _ = std::fs::remove_file(&download);
    if let Err(why) = result {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(why);
    }
    if std::fs::rename(&stage, &dest).is_err() {
        // Another test process finished first.
        let _ = std::fs::remove_dir_all(&stage);
    }
    if dest.join(".ck-complete").is_file() {
        Ok(dest)
    } else {
        Err(format!("{} is incomplete", dest.display()))
    }
}

fn stage_tool(tool: &Pinned, stage: &Path, download: &Path) -> Result<(), String> {
    std::fs::create_dir_all(stage).map_err(|e| e.to_string())?;
    if let Form::Git(commit) = tool.form {
        let dir = stage.display().to_string();
        run("git", &["init", "-q", &dir])?;
        run("git", &["-C", &dir, "fetch", "-q", "--depth", "1", tool.url, commit])?;
        run("git", &["-C", &dir, "checkout", "-q", "FETCH_HEAD"])?;
        let head = output("git", &["-C", &dir, "rev-parse", "HEAD"])?;
        if head.trim() != commit {
            return Err(format!("checked out {head}, pinned {commit}"));
        }
    } else {
        let file = download.display().to_string();
        let curl = if crate::harness::windows() { "curl.exe" } else { "curl" };
        run(curl, &["-fsSL", "--retry", "3", "-o", &file, tool.url])?;
        let bytes = std::fs::read(download).map_err(|e| e.to_string())?;
        let digest: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        if digest != tool.sha256 {
            return Err(format!("SHA-256 {digest}, pinned {}", tool.sha256));
        }
        match tool.form {
            Form::File(name) => {
                let target = stage.join(name);
                std::fs::write(&target, &bytes).map_err(|e| e.to_string())?;
                if !crate::harness::windows() {
                    run("chmod", &["+x", &target.display().to_string()])?;
                }
            }
            _ => run("tar", &["-xzf", &file, "-C", &stage.display().to_string()])?,
        }
    }
    std::fs::write(stage.join(".ck-complete"), tool.url).map_err(|e| e.to_string())
}

fn run(program: &str, args: &[&str]) -> Result<(), String> {
    output(program, args).map(drop)
}

fn output(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program).args(args).output().map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "{program} {}: {}: {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}
