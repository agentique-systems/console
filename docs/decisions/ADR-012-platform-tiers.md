# ADR-012: Windows, Linux, and macOS are equal tier-1 platforms; local verification policy

Status: Decision accepted (spec v1.2). **Verification policy is provisional and needs the
product owner's confirmation** (see "Open question"). · Spec: §11, P-11, P-12, F-041

## Decision (from the spec)

Windows, Linux, and macOS are tier-1 from M0. Windows is the primary development host.
Platform-specific code is confined to `console-platform`, `console-pty`, `console-wsl`, and
GPUI. New platform-touching code lands with implementations for all three platforms in the
same change (spec §11.1 rule 3).

This supersedes the kickoff prompt's "Windows first, POSIX only has to compile" assumption:
the spec has precedence. Recorded in STATUS.md.

## Minimum OS versions (spec §20 question 13) — provisional

| Platform | Minimum | Evidence so far |
|---|---|---|
| Windows | 10 22H2 (build 19045) | Dev machine is exactly this build. ConPTY redistributable claims 10.0.17763+. GPUI on 19045: to be confirmed by WP M0-07. |
| macOS | 13 | Spec proposal; not verifiable on this machine. |
| Linux | glibc baseline TBD | Not verifiable on this machine yet. |

## Local verification policy (what "verified" can mean on the one machine we have)

The only machine available is a Windows 10 Home 22H2 PC (12 cores, 16 GB RAM, ~35 GB free
disk). No push to a remote is authorised, so hosted CI cannot run. Therefore:

| Platform | What is verified locally | What is not |
|---|---|---|
| Windows | Everything: build, clippy, tests, spikes, scenarios, benchmarks. | — |
| Linux | `cargo check --target x86_64-unknown-linux-gnu` for every crate without C dependencies; `cfg(unix)` tests are written and compile. Runtime tests only if the local WSL2 Ubuntu distro is usable and a Rust toolchain is installed in it (see STATUS.md). | Linux GUI (Vulkan/Wayland/X11), systemd detachment, AT-SPI. |
| macOS | `cargo check --target aarch64-apple-darwin` for crates without C dependencies. | All runtime behaviour. |

A three-OS GitHub Actions workflow is written in M0 (WP M0-09) so that the remaining evidence
is produced on the first push. Until then, every STATUS.md evidence row carries a per-platform
column, and Linux/macOS rows read `compile-checked` or `pending CI`, never `verified`.

## Open question for the product owner

The spec says a milestone exits only when its criteria pass on all three platforms (§11.1
rule 2). That cannot be shown from this machine. The lead proceeds milestone by milestone with
Windows evidence plus cross-target checks, and does **not** claim tier-1 parity. Options:
(a) authorise pushing to the remote so CI runs; (b) accept "Windows verified, others
compile-checked + pending CI" as the working exit rule; (c) provide Linux/macOS runners.
