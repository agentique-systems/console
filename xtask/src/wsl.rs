//! `cargo xtask wsl-agent`: builds `console-wsl-agent` and the Linux `console` command line for
//! both WSL2 architectures and prints the SHA-256 of each binary (spec §6.10, §9.2, §13.5: "the
//! WSL agent cross-build is a `cargo xtask` subcommand"; ADR-116).
//!
//! Both are pure Rust (the command line has no GPUI, ADR-117), so they link statically for
//! `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` with the toolchain's own
//! `rust-lld` and the musl objects the Rust targets ship (`-C linker=rust-lld -C
//! linker-flavor=ld.lld -C link-self-contained=yes`): no C cross toolchain, on Windows, Linux,
//! or macOS alike. The targets must be installed (`rustup target add x86_64-unknown-linux-musl
//! aarch64-unknown-linux-musl`). A development build carries no debug information and is
//! stripped: the host installs and checks these files in every distribution, so their size is
//! start-up time.
//!
//! The binaries are copied to `<out>/wsl-agent/<arch>/console-wsl-agent` and
//! `<out>/wsl-agent/<arch>/console`, where the session host looks for what it installs (next to
//! its own executable; `--out` defaults to the cargo profile directory, `target/debug` or
//! `target/release`).

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use sha2::{Digest, Sha256};

/// The musl targets of the agent and the architecture names the session host uses.
const TARGETS: [(&str, &str); 2] =
    [("x86_64-unknown-linux-musl", "x86_64"), ("aarch64-unknown-linux-musl", "aarch64")];

/// Arguments for `cargo xtask wsl-agent`.
#[derive(clap::Args)]
pub struct Args {
    /// Build with the release profile (as shipped). Default: the dev profile.
    #[arg(long)]
    release: bool,
    /// Build only this target (one of the two musl targets).
    #[arg(long)]
    target: Option<String>,
    /// The directory below which `wsl-agent/<arch>/console-wsl-agent` goes. Default: the
    /// cargo profile directory of the host.
    #[arg(long)]
    out: Option<PathBuf>,
}

fn workspace_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap_or(manifest).to_path_buf()
}

/// The rustc flags of the agent build: the caller's (`CARGO_ENCODED_RUSTFLAGS`, or `RUSTFLAGS`
/// split at whitespace, as cargo reads them) followed by the static `rust-lld` link.
fn rustflags() -> String {
    let mut flags: Vec<String> = match std::env::var("CARGO_ENCODED_RUSTFLAGS") {
        Ok(encoded) if !encoded.is_empty() => encoded.split('\x1f').map(str::to_owned).collect(),
        _ => std::env::var("RUSTFLAGS")
            .map(|flags| flags.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default(),
    };
    for flag in ["-Clinker=rust-lld", "-Clinker-flavor=ld.lld", "-Clink-self-contained=yes"] {
        flags.push(flag.to_owned());
    }
    flags.join("\x1f")
}

/// Runs `cargo xtask wsl-agent`.
pub fn run(args: Args) -> anyhow::Result<()> {
    let root = workspace_root();
    let target_dir =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let profile = if args.release { "release" } else { "debug" };
    let out = args.out.unwrap_or_else(|| target_dir.join(profile));
    let selected: Vec<(&str, &str)> = match &args.target {
        None => TARGETS.to_vec(),
        Some(target) => match TARGETS.iter().find(|(name, _)| name == target) {
            Some(found) => vec![*found],
            None => bail!("{target} is not a target of the agent; use one of {TARGETS:?}"),
        },
    };
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    for (target, arch) in selected {
        let mut command = Command::new(&cargo);
        command
            .current_dir(&root)
            .args(["build", "--locked"])
            .args(BINARIES.iter().flat_map(|&(package, bin)| ["-p", package, "--bin", bin]))
            .args(["--target", target])
            .env_remove("RUSTFLAGS")
            .env("CARGO_ENCODED_RUSTFLAGS", rustflags())
            .envs(SMALL_DEV_BUILD);
        if args.release {
            command.arg("--release");
        }
        let status = command.status().context("cargo could not be started")?;
        if !status.success() {
            bail!(
                "the agent and the command line did not build for {target} ({status}); is the \
                 target installed? rustup target add {target}"
            );
        }
        let dir = out.join("wsl-agent").join(arch);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        for (_, bin) in BINARIES {
            let built = target_dir.join(target).join(profile).join(bin);
            let bytes =
                std::fs::read(&built).with_context(|| format!("reading {}", built.display()))?;
            let copy = dir.join(bin);
            std::fs::write(&copy, &bytes).with_context(|| format!("writing {}", copy.display()))?;
            let digest: String =
                Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect();
            println!("{digest}  {target}  {} bytes  {}", bytes.len(), copy.display());
        }
    }
    Ok(())
}

/// The package and binary of the agent and of the command line, which the session host ships
/// for WSL2 under these file names.
const BINARIES: [(&str, &str); 2] =
    [("console-wsl-agent", "console-wsl-agent"), ("console", "console")];

/// What makes a development build of the two small: no debug information, stripped. A release
/// build strips its debug information anyway.
const SMALL_DEV_BUILD: [(&str, &str); 2] =
    [("CARGO_PROFILE_DEV_DEBUG", "false"), ("CARGO_PROFILE_DEV_STRIP", "symbols")];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_static_link_comes_after_the_callers_flags() {
        let flags = rustflags();
        let parts: Vec<&str> = flags.split('\x1f').collect();
        assert!(parts.ends_with(&[
            "-Clinker=rust-lld",
            "-Clinker-flavor=ld.lld",
            "-Clink-self-contained=yes"
        ]));
    }

    #[test]
    fn both_architectures_are_built() {
        assert_eq!(TARGETS.map(|(_, arch)| arch), ["x86_64", "aarch64"]);
    }

    /// Spec §9.2: the Linux `console` ships beside the agent, under the name the session host
    /// looks for (`console_host::kernel::WslSetup::installed`).
    #[test]
    fn the_agent_and_the_command_line_are_built() {
        assert_eq!(BINARIES.map(|(_, bin)| bin), ["console-wsl-agent", "console"]);
    }
}
