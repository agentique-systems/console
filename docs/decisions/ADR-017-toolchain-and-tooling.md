# ADR-017: Toolchain pin, build entry points, and local resource tooling

Status: Accepted (2026-11-14) · Spec: §13.5, F-047, §21 item 1

## Decision

1. **Toolchain.** Rust 1.97.1 (`rust-toolchain.toml`, `profile = "minimal"`, rustfmt + clippy),
   edition 2024, resolver 3. Chosen because it is already installed on the dev machine; see
   ADR-016 for the one reason it may move to 1.98.1. Cross targets
   `x86_64-unknown-linux-gnu` and `aarch64-apple-darwin` are installed for `cargo check` only.
2. **Contributor entry points are plain cargo.** `cargo build`, `cargo test`, and
   `cargo xtask <task>` (alias in `.cargo/config.toml`) work on all three platforms with only
   the Rust toolchain and the platform's native C toolchain (spec §13.5). Automation is Rust:
   `cargo xtask bootstrap | ci | hygiene | conpty | vt | remote`.
3. **`scripts/*.ps1` are not part of the contributor workflow.** `cargo-slot.ps1`,
   `ci-gate.ps1`, `disk-gc.ps1`, and `dev-env-probe.ps1` are bootstrap-period agent tooling for
   the resource-limited machine the agent team runs on (build slots, shared target directory,
   disk guard); spec §13.5 allows scripts only as thin wrappers around `cargo xtask`. They wrap
   cargo and are never required to build or test. They need PowerShell 7,
   installed user-level with `dotnet tool install --global PowerShell --version "7.5.*"`.
4. **Dependencies.** Versions live in `[workspace.dependencies]`; members select features.
   Licences are enforced by `cargo deny` (`deny.toml`): MIT, Apache-2.0, BSD, ISC, Zlib,
   Unicode, MPL-2.0, plus 0BSD/BSL-1.0/CC0-1.0/MIT-0. No GPL or AGPL.
5. **Console's licence** is MIT OR Apache-2.0 (kickoff decision; spec §21 item 1, still open for the product owner).
6. **`console-client`** (connect-or-autostart, handshake, request/reply, stream subscriptions)
   is in the spec's crate list (§14.1) and is shared by the GUI, the CLI, and tests; the
   dependency direction is §14.2.

## Consequences

- A fresh Windows machine needs: Rust (rustup), Visual Studio Build Tools with the C++ workload
  and a Windows SDK, and Git. Nothing else is required to build and test the non-GUI crates.
