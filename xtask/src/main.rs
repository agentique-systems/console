//! `cargo xtask`: build, codegen, packaging, and CI helper tasks, written in Rust so that
//! development needs no Bash, PowerShell, or Make on any platform (spec §11.4, F-047).

use clap::{Parser, Subcommand};

mod bench;
mod bootstrap;
mod ci;
mod conpty;
mod hygiene;
mod remote;
mod vt;
mod wsl;

#[derive(Parser)]
#[command(name = "xtask", about = "Console build automation (spec §11.4)")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the benchmarks on the reference builder and judge them against the baselines (spec §1.5).
    Bench(bench::Args),
    /// Install the developer tools the workspace needs (user-level only).
    Bootstrap(bootstrap::Args),
    /// Run the integration gate: fmt, clippy, tests, cargo-deny, hygiene.
    Ci(ci::Args),
    /// Fetch and verify the pinned side-by-side ConPTY build (Windows; ADR-111).
    Conpty(conpty::Args),
    /// Repository hygiene checks (spec §11.4, §11.1 rule 4, §12 dependency direction).
    Hygiene(hygiene::Args),
    /// Builds, tests, and benchmarks on disposable EC2 builders (spec §13.5; docs/infra/remote.md).
    Remote(remote::Args),
    /// Build the pinned libghostty-vt static library with the pinned Zig (spec §5.7).
    Vt(vt::Args),
    /// Build the WSL2 agent for both musl targets and print their SHA-256 (spec §6.10, §13.5).
    WslAgent(wsl::Args),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Bench(args) => bench::run(args),
        Command::Bootstrap(args) => bootstrap::run(args),
        Command::Ci(args) => ci::run(args),
        Command::Conpty(args) => conpty::run(args),
        Command::Hygiene(args) => hygiene::run(args),
        Command::Remote(args) => remote::run(args),
        Command::Vt(args) => vt::run(args),
        Command::WslAgent(args) => wsl::run(args),
    }
}
