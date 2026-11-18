# M0 exit: the fresh-machine check (spec §17)

Claim: a fresh Windows machine with the documented prerequisites can clone, build, test, and
run a dev instance. Method: `cargo xtask remote fresh` (docs/infra/remote.md, "Fresh machine").
A new Windows Server 2025 from the latest base image (`Windows_Server-2025-English-Full-Base-
2026.11.11`, m6i.2xlarge: 8 vCPU, 32 GiB, 100 GiB gp3) with only the SSM agent, the guard, the
AWS CLI (the farm's own tool), and the standard user `console-runner` logged on to the desktop.
The steps are `scripts/fresh/*.ps1`, each the README's command. SYSTEM stands in for the
administrator (Git, Build Tools); everything after runs as `console-runner` in its desktop
session, with the user's `Path` read anew before each step (a new terminal). Installers are
pinned by version and SHA-256 (`xtask/src/remote/pins.rs`). The repository comes from the run's
git bundle instead of GitHub (the machine has no credentials for the private repository);
nothing else differs from the README.

## Run 4 (the clean run): every README step unmodified, all green

Run at commit `cd302d7` (README as fixed in `70e88ea`). Wall time 42 minutes from the launch request (SSM online after 70 s, desktop after 86 s).

| Step (README) | Time | Disk used | Downloaded |
|---|---|---|---|
| farm: AWS CLI (not a README step) | 60 s | 0.1 GiB | 50 MiB |
| git (Git for Windows 2.56.0.4, SYSTEM) | 24 s | 0.3 GiB | 66 MiB |
| build-tools (VS Build Tools 17.14.44, C++ workload with recommended components, SYSTEM) | 203 s | 6.1 GiB | 2,212 MiB |
| rustup (rustup-init 1.29.3, `-y`) | 113 s | 1.5 GiB | 155 MiB |
| `git clone` (bundle) | 9 s | 0.02 GiB | 0.6 MiB |
| `cargo xtask bootstrap` (builds cargo-nextest and cargo-deny; installs toolchain 1.97.1) | 821 s | 4.3 GiB | 909 MiB |
| `cargo xtask conpty` | 1 s | 0 | 1.8 MiB |
| `cargo xtask vt` (Zig, libghostty-vt) | 220 s | 0.4 GiB | 10 MiB |
| `cargo build`, `cargo build -p console` | 366 s | 2.8 GiB | 23 MiB |
| `cargo xtask ci` | 375 s | 4.4 GiB | 65 MiB |
| dev instance (`consoled --foreground --channel dev`, `console --channel dev`) | 151 s | 0.4 GiB | 0 |
| `nextest run -p console-platform --test procenv_windows` | 32 s | 0.2 GiB | 0 |
| **Total** | **~40 min** | **~22 GiB** | **~3.5 GiB** |

(Disk figures are growth of used space in the step; the step that follows reuses downloads, so
they overlap a little. Disk figures of the SYSTEM steps vary between runs by the size of
Windows' own temporary files.)

Results:

- `cargo xtask ci` passed in 372 s: fmt ok, hygiene ok (0 violations, 25 warnings), clippy ok,
  nextest 2393 passed 0 failed, deny ok; the target checks were skipped with reasons
  (host target; `aarch64-pc-windows-msvc` std not installed; Linux and macOS C dependencies).
- Dev instance: `console` showed its window (title "Console", responding) with the workspace
  list and "Daemon: connected (version 0.1.0)" at the bottom; `consoled` ran, responding.
  Screenshot: `docs/progress/m0-fresh-machine/dev-window.png` (the EC2 display is 800x600, so
  the window is larger than the screen). `console daemon status` does not exist yet (F-044, P1,
  not implemented): the daemon's status is evidenced by the window's status line and the two
  processes.
- `procenv_windows` in the interactive session: 12 passed, 0 failed (the M0-19 follow-up is
  closed). Session: console-runner, interactive, Medium integrity, `CONSOLE LOGON`.

## Where the README was wrong, missing, or ambiguous (run 1; fixed)

Run 1 (same machine type, steps resumed twice after faults of the check tool itself) found:

1. `cargo` and `git` are only on `PATH` in a terminal opened after the installs: the
   Prerequisites now say so. (Run 2 failed exactly there when the harness reused one terminal;
   the harness now reads `Path` anew per step.)
2. The workload name was ambiguous: it must include the recommended components (they carry
   the Windows SDK). Said so.
3. `cargo xtask bootstrap` was described as "installs"; it compiles two tools from source:
   about 12 minutes and 900 MB. Said so.
4. Stale "(from M0-xx)" notes and "There is nothing to use yet" were removed; the dev-instance
   section says what the window shows and that `console daemon status` is not there yet.
5. The Clone section now says what was tested (Windows Server 2025, not yet Windows 10/11).

Not README faults, found by the check: `hygiene::this_repository_passes_hygiene` failed on main
because of `vendor/gpui_windows` (fixed on main by the lead in `e315e04` while this ran).

## Runs

| Run | Result |
|---|---|
| 1 (spot) | all steps green except `ci`, whose clippy and nextest failed on a compile error of this work's own unit test (the step ran the committed tree); `dev` and `procenv` green on the same machine; screenshots and README findings above |
| 2 (spot) | failed at `bootstrap`: `cargo` not found (harness reused the terminal's `Path`) |
| 3 (spot) | lost to a spot interruption during `bootstrap`; the fresh machine now launches on demand |
| 4 (on demand) | all 12 steps green, no deviation |

## What differs from a Windows 10/11 desktop PC (EC2 cannot offer)

- Windows Server 2025 (desktop experience), not Windows 10 22H2 or 11; Windows 10's in-box
  ConPTY, the console host the README's users have, is not exercised (the pinned ConPTY pair
  is used on both).
- No GPU: EC2's basic display adapter, 800x600; GPUI renders (software), real GPU paths and
  high-DPI are not exercised. No second monitor, no input devices, no sleep or lock.
- A single administrator-less standard user created by the check; no Microsoft account, no
  OneDrive-redirected folders, no Defender exclusions of a developer machine, no corporate
  proxy, no antivirus other than Windows Defender defaults.
- Fast network (about 3.5 GiB downloaded in a few minutes); a slow connection would stretch
  `build-tools` and `bootstrap`.
- The repository arrived as a git bundle, not from GitHub (credentials, rate limits, and
  `core.autocrlf` of a user's Git are not exercised; `.gitattributes` forces LF).
