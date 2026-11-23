# Console

Console is a native desktop development environment built in Rust with GPUI: a fast,
terminal-compatible shell experience with built-in multiplexing backed by a daemon.
Its primary content model is a typed block stream of commands, output, and rich content,
not one global character grid. The specification targets Windows, Linux, and macOS as
equal tier-1 platforms, with WSL2 sessions on Windows.

**Platform status today (ADR-109):** Windows is verified on a development machine and on EC2
builders; Linux (Ubuntu 24.04, arm64) runs the same gates on EC2 builders, including a desktop
in memory for the GUI (`docs/infra/remote.md`); macOS code is compile-checked (`cargo check
--target …`) and has never been run. The CI workflow in `.github/workflows` has not run yet.

The specification is the source of truth: [`docs/spec/Console_Specification_v2.1.md`](docs/spec/Console_Specification_v2.1.md).
Decisions are in [`docs/decisions/`](docs/decisions/), progress in [`docs/progress/STATUS.md`](docs/progress/STATUS.md).

**Status:** Milestone 0 (foundations). The daemon and an empty application window run; there is
nothing to use yet.

## Prerequisites

Building needs only Git, Rust, and the platform's native C toolchain (spec §11.4). No WSL2,
MSYS2, Git Bash, PowerShell 7, or Make is required.

| Platform | Install once |
|---|---|
| Windows 10 22H2+ / 11 | [Git](https://git-scm.com), [rustup](https://rustup.rs) (default options), and the Visual Studio Build Tools (or Visual Studio) with the "Desktop development with C++" workload, including its recommended components: MSVC compiler plus a Windows 10/11 SDK. Open a new terminal after installing, so that `git` and `cargo` are on `PATH`. |
| macOS 13+ | Xcode Command Line Tools (`xcode-select --install`) and [rustup](https://rustup.rs). |
| Linux (glibc) | Git, a C toolchain, curl, and [rustup](https://rustup.rs). Debian/Ubuntu: `sudo apt-get install -y git build-essential pkg-config curl`, then `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \| sh -s -- -y` and `. "$HOME/.cargo/env"` (or open a new terminal), so that `cargo` is on `PATH`. |

Linux only, and only for the GUI crates: GPUI needs system packages (its Vulkan renderer, the
Wayland and X11 backends, fontconfig and FreeType). Debian/Ubuntu:

```sh
sudo apt-get install -y libfontconfig-dev libfreetype-dev libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev libx11-dev libx11-xcb-dev libxcb1-dev libvulkan-dev libvulkan1
```

The window needs a Vulkan driver at run time: a desktop has one for its GPU; without a GPU,
Mesa's software one (`sudo apt-get install -y mesa-vulkan-drivers`) works. The kernel tests use
the shells they find (bash, zsh, fish, PowerShell 7) and print `SKIP` for a missing one.

Console has one emulator library, libghostty-vt (ADR-103). `cargo xtask vt` downloads the
pinned Zig toolchain and library source, verifies their SHA-256 values, and builds the library
into a cache under your user directory; run it once before the first build, and again for each
`--target` you check. `cargo build` itself never downloads anything: without the library the
build of `console-terminal` stops and tells you to run `cargo xtask vt`.

rustup installs the pinned toolchain from `rust-toolchain.toml` by itself the first time
`cargo` runs in the repository.

## Clone, bootstrap, build, test

The commands are meant to be the same in every shell on every platform. They have been run on
a fresh Windows Server 2025 with exactly the prerequisites above (ADR-109, `cargo xtask remote
fresh`). For a fresh Ubuntu 24.04, `cargo xtask remote fresh --os linux-arm64` has the steps for the
same check, which has not run yet; on macOS they are untested.

```sh
git clone https://github.com/agentique-systems/console.git
cd console

cargo xtask bootstrap    # checks the toolchain; builds cargo-nextest and cargo-deny from source (user-level)
cargo xtask conpty       # Windows only: fetch the pinned ConPTY build
cargo xtask vt           # builds the pinned libghostty-vt library, once per target (see below)

cargo build              # everything except the GUI crates
cargo test               # or: cargo nextest run
cargo xtask ci           # the full gate that CI runs
```

`cargo xtask bootstrap` never needs Administrator or root rights and never edits `PATH`. On a
machine without those two tools it compiles them: about 12 minutes and 900 MB of downloads on
an 8-core machine (the pinned toolchain is also downloaded on the first `cargo` command).
`cargo xtask bootstrap --check` only reports what is missing.

The GUI crates (`console-ui`, `console-gui`) are not built by default because GPUI is heavy:

```sh
cargo build -p console -p console-gui   # the command line and the window it starts
cargo xtask ci --gui            # the gate for the GUI crates
```

## Run a development instance

Development builds use the `dev` channel: their own pipe or socket name and their own data
directory, so they never touch the sessions of an installed Console (spec §11.4 "Debugging").
Both programs run in the foreground, so a debugger can attach.

```sh
cargo run -p consoled -- --foreground --channel dev    # the daemon
cargo run -p console-gui -- --channel dev              # the window
```

The window shows the empty workspace list and, at the bottom, "Daemon: connected".
`console --channel dev daemon status` says the same from a terminal (spec F-044).

## Try a build

With access to the project's EC2 build farm ([`docs/infra/remote.md`](docs/infra/remote.md)),
one command makes a Windows build to try without building anything on your PC:

```sh
cargo xtask remote try
```

It builds `console`, `consoled`, and `console-host` in release mode from your committed `HEAD`
on a build machine of its own (no compiler cache), packages them with the pinned ConPTY pair
and the Visual C++ runtime they need, and downloads the package to
`%LOCALAPPDATA%\console-dev\try\<run>\`, checking every file against the SHA-256 list that
build machine reported through AWS Systems Manager. It starts nothing. The folder's
`README.txt` says what the build is and gives the lines to start it, to stop everything it
started, and to remove it. Started with that line, a trial build uses a release channel of
its own (`try-<run>`) and keeps its data in its own folder, so it never touches another
Console or your `dev` instance; started any other way (a double-click), it runs on `stable`.

## The gate

`cargo xtask ci` is the gate. It runs these steps in this order; every step runs even when an
earlier one failed, the summary lists each as ok, FAILED, or skipped, and the exit code is that
of the first failure:

| Step | What it runs |
|---|---|
| `fmt` | `cargo fmt --all --check` |
| `hygiene` | `cargo xtask hygiene` |
| `clippy` | `cargo clippy --all-targets -- -D warnings` |
| `nextest` | `cargo nextest run --profile ci` |
| `check` | one `cargo check` per spec §13.5 target (targets whose standard library is not installed are skipped, with the reason) |
| `deny` | `cargo deny check licenses advisories bans sources` |

Options: `-p <crate>` (repeatable) limits clippy and the tests to some crates, `--gui` adds
the GUI crates, `--skip <step>` skips a step (`--skip check` skips every target check).

`cargo xtask hygiene` checks the repository rules mechanically (`--fix-hints` explains how to
fix each kind of violation):

- no symbolic links, no names that differ only in case, no names Windows cannot create,
  paths of at most 140 characters;
- LF line endings in shell scripts, and the required `.gitattributes` rules;
- OS-specific `cfg` only in the adapter crates (`console-platform`, `console-pty`,
  `console-wsl`) and the GPUI glue (spec §11.1 rule 4);
- the crate dependency direction of spec §12 (domain and protocol crates have no GPUI and
  no I/O; the pure crates `console-text` and `console-document-view` have no
  GPUI and no Tokio; daemon crates have no GPUI; GUI crates have no PTY, store, or VT library);
- no `todo!()`, no untagged `unimplemented!()`, and no `#[ignore]` without a
  `// STATUS: <reason>` comment.

Rule 6 does not see a `cfg` whose predicate a macro builds (`#[cfg($t)]`) or run-time checks
such as `std::env::consts::OS`; those stay a review matter.

[`.github/workflows/ci.yml`](.github/workflows/ci.yml) is written to run the same two commands
on Windows, Linux, and macOS, but it has never run: no push has been authorised yet. Until
it does, the Linux and macOS results are pending.

## Repository layout

```text
apps/console        the command line (no GPUI); without a command it starts the window
apps/console-gui    the window: the GPUI application (Windows-subsystem on Windows, ADR-117)
apps/consoled       per-user daemon that owns sessions
crates/             console-domain, console-protocol, console-platform, console-pty, ...
xtask/              cargo xtask: bootstrap, ci, hygiene, conpty, vt, remote (Rust only)
integration-tests/  behaviour across crates
benchmarks/         the spec §2.4 metrics
docs/               spec, decisions (ADRs), progress
scripts/            orchestration for the resource-limited agent machine; not needed to build or test (ADR-017)
```

## Licence

MIT OR Apache-2.0 ([`LICENSE-MIT`](LICENSE-MIT), [`LICENSE-APACHE`](LICENSE-APACHE)).
