//! `cargo xtask ci`. Implemented by WP M0-09.

/// Arguments for `cargo xtask ci`.
#[derive(clap::Args)]
pub struct Args {}

/// Runs `cargo xtask ci`.
pub fn run(_args: Args) -> anyhow::Result<()> {
    unimplemented!("WP M0-09")
}
