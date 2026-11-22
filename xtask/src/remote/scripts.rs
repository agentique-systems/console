//! The scripts that run on builders: user data (the self-destruct, and the auto-logon of a
//! desktop builder), the job of a run, the desktop probe, and the image bake. Linux scripts are
//! bash, Windows scripts are Windows PowerShell 5.1 (what the SSM document
//! `AWS-RunPowerShellScript` and EC2Launch run).
//!
//! Scripts are fixed templates with `@NAME@` placeholders. Every value is quoted for its
//! language before it is substituted ([`sh_quote`], [`ps_quote`]); the cargo arguments of a run
//! are the only values that come from the user, and [`check_args`] rejects what cannot be
//! passed safely. No script is encoded or obfuscated: what is sent is what is shown.
//!
//! # Builder layout
//!
//! | | Linux | Windows |
//! |---|---|---|
//! | running-command markers | `/var/console/active/<run>` | `C:\console\active\<run>` |
//! | last activity | `/var/console/last-activity` | `C:\console\last-activity` |
//! | guard, task scripts | `/usr/local/sbin/console-guard` | `C:\console\guard.ps1`, `C:\console\tasks\` |
//! | hydration at boot (script, log) | `/usr/local/sbin/console-hydrate`, `/var/console/hydrate.log` | `C:\console\hydrate.ps1`, `C:\console\hydrate.log` |
//! | a run's directory (new for each run) | [`LINUX_RUNS`]`/<run>` | [`WINDOWS_RUNS`]`\<run>` |
//! | the run files SYSTEM reads | (root's own `/var/console/out-<run>`) | [`WINDOWS_RUN_FILES`]`\<run>` |
//! | the run's directory on its scratch volume ([`SCRATCH_DIR_VAR`]) | [`LINUX_SCRATCH_MOUNT`]`/<run>` | [`WINDOWS_SCRATCH_DRIVE`]`:\<run>` |
//! | Rust | `/opt/rustup`, `/opt/cargo` | `C:\rust\rustup`, `C:\rust\cargo` |
//! | developer cache (`CONSOLE_DEV_CACHE`) | [`LINUX_DEV_CACHE`] | [`WINDOWS_DEV_CACHE`] |
//!
//! A builder runs one command at a time (its lease, see `lease.rs`). Each run gets a new
//! directory named after the run, so `sccache` hits across runs for the dependencies (their
//! paths in `CARGO_HOME` stay the same) but not for the workspace's own crates.
//!
//! # Scratch volume
//!
//! A builder's root volume is restored from its image lazily: the first access of each block
//! fetches it, at a few MiB/s, so writes that land on such blocks wait (M-08's flood met chunk
//! flushes of 150–900 ms that way). `remote run --scratch-volume <GiB>` (a builder of the run's
//! own) attaches a new, empty gp3 volume at launch, which has its full performance from the
//! first block. Before the command, root or SYSTEM finds it (the one disk of exactly that size
//! that is neither the boot disk nor holds a partition or file system), formats it (Linux:
//! ext4 with its inode tables written at once, so no background initialisation runs while the
//! command measures; Windows: NTFS), mounts it ([`LINUX_SCRATCH_MOUNT`],
//! [`WINDOWS_SCRATCH_DRIVE`]), and makes the run's directory on it, given to the user while it is
//! empty, as with the run's directory. The command finds that directory in
//! [`SCRATCH_DIR_VAR`]. The volume is deleted with the builder.
//!
//! # What an image holds besides the tools
//!
//! The bake clones the checkout's `HEAD` (a bundle, as for a run) and, as the builder's
//! standard user, runs `cargo fetch --locked` (the dependency cache, in `CARGO_HOME`) and, with
//! `CONSOLE_DEV_CACHE` set to a staging directory of its own, `cargo xtask conpty` (Windows: the
//! pinned ConPTY pair) and `cargo xtask vt` for the targets of [`vt_targets`] (libghostty-vt,
//! built exactly as on a developer's PC). Root and SYSTEM run no code of the repository. Once no
//! process of the user is left, root/SYSTEM copies what a build uses, plain files and
//! directories only (a link fails the bake), into the image's developer cache and checks it
//! there: the ConPTY pair against its SHA-256 pins (`console_pty::pin`), each library's stamp
//! against the stamp of the pinned inputs (`vt_pin::stamp_text`). A library is built, not
//! downloaded, so it has no hash of its own to check; its stamp names what it was built from,
//! and the bake builder runs nothing else. The user then deletes its staging directory itself,
//! and empties its profile (Windows; the registry hives its logon holds stay) or its home
//! directory (Linux, filled again from `/etc/skel`; its crontab is removed) before the image
//! is made.
//!
//! Every job sets `CONSOLE_DEV_CACHE` to that cache, so the tests and the `console-terminal`
//! build script find both where they look on a developer's PC; no run builds the library. The
//! cache belongs to root/SYSTEM and is read-only for the build user. Windows jobs also set
//! `CONSOLE_REQUIRE_PINNED_CONPTY=1` (the image has the pair, so a pinned test that would skip
//! fails instead), and `--direct-nextest` jobs set `CONSOLE_REQUIRE_DETACHMENT=1`. The Linux
//! images also carry GPUI's build dependencies ([`GPUI_LINUX_PACKAGES`]); the Windows image
//! carries the input methods and keyboard layouts of [`INPUT_METHODS`] in the standard user's
//! language list (the IMEs are part of Windows Server; nothing is downloaded for them), and the
//! programs of the acceptance scenarios (spec §18): Neovim (D) and Python (E) on the machine
//! Path, and Git Bash (F, G) at its fixed location, each checked by version as SYSTEM and, by
//! name, as the standard user.
//!
//! # Hydration at boot (Windows)
//!
//! A builder's volume is restored from the image lazily: the first read of each block is a
//! network fetch (the first start of PowerShell took half a minute on a new builder). The image
//! has a SYSTEM task, `console-hydrate`, that runs at every boot at below-normal priority and
//! reads the trees of [`hydrate_trees`] once, several at a time ([`HYDRATE`]), logging per tree
//! what it read and when to `C:\console\hydrate.log`. It only reads, follows no link, and reads
//! only trees the bake checked console-runner cannot write (a tree it could write is left out).
//! No job waits for it.
//!
//! # Who runs the command
//!
//! SSM runs every script as root (Linux) or SYSTEM (Windows). The user's cargo command does not
//! run with those rights unless `--as-system` is given (meant for image and setup steps, on a
//! builder of its own):
//!
//! - **Linux:** the image has a user `runner` without sudo rights; the job runs
//!   `sudo -u runner -H env … /opt/cargo/bin/cargo …` (sudo starts from a clean environment).
//! - **Windows:** the image has a standard local user `console-runner` (member of `Users` only,
//!   granted "Log on as a batch job"). For each run the SYSTEM part of the job generates a
//!   random password on the instance, sets it on the account, registers the run's scheduled
//!   task for that user with that password and run level `Limited` ("run whether the user is
//!   logged on or not"), and starts it: an ordinary Medium-integrity batch logon with the
//!   user's own profile. The password exists only in that process's memory and in Task
//!   Scheduler's credential store; it is never printed, logged, or sent anywhere, and the task
//!   is unregistered when the run ends. (S4U tasks, which need no password, are refused with
//!   "Access is denied" when SYSTEM registers them for another user, with or without the batch
//!   right.) With `--as-system` the same script runs as a child process instead. No WMI, no
//!   token manipulation: Task Scheduler is the standard way for a service to start a program as
//!   another user. The task runs `powershell.exe -NoProfile`, and the script replaces its whole
//!   environment with one SYSTEM made for the run (see below).
//! - **Windows, `--desktop`:** on a desktop builder (below) the task is registered for
//!   `console-runner` with logon type `Interactive` ("run only when the user is logged on") and
//!   run level `Limited`: it runs in the user's desktop session with the session's own
//!   Medium-integrity token and stores no password; desktop runs never set one.
//!
//! A run's command is `cargo <args>`, or with `--direct-nextest` `cargo-nextest <args>`
//! ([`Program`]), optionally after one `cargo` command (`--prepare`), each called by its full
//! path in the toolchain. Run directly, `cargo-nextest` is the parent of the test processes: on
//! Windows they are then not inside the kill-on-close job that `cargo` puts around everything it
//! starts and that forbids breakaway, so a test can start a process detached the way the
//! product does (spec §6.3, §6.8).
//!
//! Every job log starts with the identity it runs under (`id`, `whoami /user /groups`).
//! Compilations go through `sccache`, whose server runs the compiler: the user's runs and
//! `--as-system` runs use different server ports, so a SYSTEM server never compiles user code.
//!
//! # Threat model
//!
//! Builders are disposable and run Console's own code. Protected:
//!
//! - No escalation to root or SYSTEM. Root and SYSTEM never delete, re-permission, take
//!   ownership of, walk, or read by name anything the user can write. Each run gets a new
//!   directory under a parent of root's/SYSTEM's, given to the user while it is empty; the
//!   user's next run on a Windows builder deletes the earlier ones itself, as the user (Linux
//!   builders serve one run). Windows SYSTEM reads exactly two files of a run, `job.log` and
//!   `exit-code` (a trial build adds its package list, which SYSTEM keeps in
//!   `C:\console\kept\<run>`; see [`trial`]), which it creates itself in a directory of its own
//!   before the user gets any access, and reads through handles it opened then and keeps
//!   open: the user may read and
//!   write them, but cannot delete, rename, re-permission, or own them, nor create anything
//!   next to them. Linux root reads only its own output directory. The user's own job uploads
//!   everything else of the results (`--no-follow-symlinks`), and on Windows the log and status
//!   too. SYSTEM frees no space: a Windows job reports a nearly full disk ([`BUILDER_FULL`]),
//!   and the run's client retires the builder (no later run takes it).
//! - Nothing root or SYSTEM runs or finds by name is the user's. Root's part of a Linux job and
//!   the guard use the fixed [`LINUX_ROOT_PATH`]; the SYSTEM part of a Windows job, the guard,
//!   and the bake call every program by its full path under `%SystemRoot%\System32` (or
//!   `Program Files`) and set a fixed system `Path`. `C:\console` (guard, task scripts, markers,
//!   run files) and `C:\r` have no inherited permissions: SYSTEM and Administrators full
//!   control, Users read and execute. Each image bake fails if any directory on root's PATH,
//!   `/var/console`, `/var/console/active`, `/opt/rustup`, or `/opt/cargo/bin`, or on the Windows
//!   machine Path, or `C:\console`, `C:\console\tasks`, `C:\console\active`,
//!   `C:\console\runs`, `C:\r`, or `C:\rust`, is owned or writable by the user or one of its
//!   token's groups (an owner can always change the permissions; a missing directory counts as
//!   writable when its nearest existing parent is), and if any entry of the developer cache, the
//!   toolchain (`rustup`, `cargo\bin`), the cargo configuration, or `C:\.cargo` is (every
//!   entry, recursively; a link counts as unsafe). Positive controls show that the checks see a
//!   writable and a user-owned directory.
//! - The guard, the deadline, and the shutdown backstop cannot be defeated by a run (they are
//!   root's/SYSTEM's), and the instance role gives a run nothing beyond what remote.md lists.
//! - The toolchain and the build configuration later runs read: `rustup` and `cargo\bin`
//!   belong to root/SYSTEM and are read-only for the user, and so is the cargo configuration of
//!   `CARGO_HOME` (`config.toml`, and `config`, a hard link to it, so that the user can create
//!   neither name; cargo sees one file and does not warn) and `C:\.cargo` (where cargo would
//!   look for a configuration above the Windows runs' directories). The user may add entries to
//!   `CARGO_HOME` (cargo's caches and lock files) but not replace or delete what is there. On
//!   Windows the job's PowerShell runs with `-NoProfile` and, from its first statement,
//!   PowerShell's own modules only, and its script replaces its whole environment with one
//!   SYSTEM makes for the run; git reads an empty global configuration of SYSTEM's.
//!
//! Not protected: code under test can falsify its own run's results (a build script can do
//! anything the user can). It can also leave state in the reused account that affects later
//! runs on the same Windows builder: its saved and volatile environment (`HKCU\Environment`,
//! `HKCU\Volatile Environment`, which reach the job's PowerShell before its script replaces
//! the environment), autostart entries (Run keys, the Startup folder),
//! per-user COM registrations, the profile's other per-user settings and caches (the sccache
//! directory among them), the extracted sources in cargo's registry cache, and entries in the
//! shared sccache bucket. That is the same class as the S3 cache scoping that is deferred, and
//! it is accepted for disposable builders that run Console's own code. Between runs SYSTEM
//! ends the user's processes and scheduled tasks, and logs a desktop builder's user off, as
//! hygiene, not as a boundary ([`PS_STOP_RUNNER`], [`SH_STOP_RUNNER`]).
//!
//! # Desktop builders (Windows)
//!
//! A builder launched for `remote run --desktop` gets user data that, after installing the
//! guard, sets up the auto-logon of `console-runner` and restarts the builder once
//! ([`WINDOWS_DESKTOP_SETUP`]): it generates a random password on the instance, sets it on the
//! account, and stores it only as the LSA secret `DefaultPassword` (where Winlogon reads the
//! auto-logon password; LSA secrets are readable only with SYSTEM or administrator rights, not
//! by `console-runner`), with `AutoAdminLogon=1`, `ForceAutoLogon=1`, and the user name in the
//! Winlogon key. The password is never printed, logged, written to a file or a registry value,
//! or sent anywhere. After the restart Winlogon logs the user on to the console session;
//! [`desktop_probe`] waits for its shell. Before and after each run the job logs the user off
//! and waits for the fresh session Winlogon opens; that session is kept, every older process of
//! the user is killed (hygiene, see "Threat model"). The builder is disposable like every builder: no inbound access, the
//! guard, and only desktop runs, one at a time. The image gives the user a desktop fit for GUI
//! tests: no screen saver (it would lock the session), `ForegroundLockTimeout` 0 (a window may
//! take the foreground without user input), the display never turns off. A desktop job saves a
//! screenshot of the desktop every [`SCREENSHOT_EVERY_SECS`] seconds when it changed, at most
//! [`SCREENSHOT_MAX`], in `screenshots/` of the results.
//!
//! # Desktop builders (Linux)
//!
//! A Linux builder serves one run, so its desktop is made by the job, not by user data
//! ([`SH_DESKTOP`], [`SH_DESKTOP_SESSION`]): as `runner`, in a D-Bus session of the run's own
//! (`dbus-run-session`), an X server in memory (Xvfb, display [`LINUX_X_DISPLAY`]) or with
//! `--sway` a headless sway (pixman renderer, no Xwayland), Mesa's software Vulkan (lavapipe)
//! for GPUI's renderer (the image has no GPU), the AT-SPI bus switched on, and a screenshot every
//! [`SCREENSHOT_EVERY_SECS`] seconds when the screen changed; then the command. Root makes only
//! the empty screenshot directory and gives it to `runner`; `runner`'s collection uploads it.
//! With `--user-manager` root lets `runner` linger ([`SH_USER_MANAGER`]): logind starts its
//! systemd user manager, whose runtime directory and session bus the command (and a desktop)
//! then use; the job ends both when the run ends. The image carries the displays, their input
//! and screenshot tools, lavapipe, AT-SPI, IBus with Mozc, and CJK and emoji fonts
//! ([`LINUX_DESKTOP_PACKAGES`]).
//!
//! # WSL builders (Windows)
//!
//! `remote run --wsl` runs on a Windows builder whose type supports nested virtualization,
//! launched with it enabled (Hyper-V as the guest's hypervisor; Windows then turns off
//! Credential Guard and VSM itself), from the `windows-wsl` image: the Windows image plus the
//! WSL features ([`WSL_FEATURES`]), the pinned WSL package, and the pinned Ubuntu 24.04 root
//! file system in the developer cache ([`WSL_ROOTFS`], read-only for the user). Its bake needs
//! one restart for the features: the first part ends by requesting it ([`PS_WSL_RESTART`]), and
//! after it [`bake_wsl_finish`] checks the features, the package, and the root file system and
//! completes the image. Distributions are per Windows user, so each run's own task, as
//! `console-runner`, unregisters what an earlier run registered and imports a fresh
//! [`WSL_DISTRO`] into its run directory with a default user that is not root
//! ([`PS_WSL_SETUP`]); the run ends with `wsl --shutdown`. Root inside the distribution is
//! `console-runner`'s to take (`wsl -u root`), as on any developer's PC: the distribution is
//! the user's, not a boundary. With `--bare-metal` the same image runs on a bare-metal type,
//! which needs no nested virtualization.
//!
//! # GPU builders (Windows)
//!
//! `remote run --desktop --gpu` runs on a desktop builder with an NVIDIA GPU, which serves the
//! run alone. Its user data installs the NVIDIA GRID driver before the desktop setup's restart
//! ([`WINDOWS_GPU_SETUP`]): the run's client copies the pinned object version of AWS's driver
//! bucket ([`pins::NVIDIA_GRID`]) into the farm's bucket under `bundles/` (which builders may
//! read but not write; the builders' role cannot read AWS's bucket), and the builder downloads
//! it with its role, checks its pinned SHA-256 and NVIDIA's valid Authenticode signature, installs
//! it silently, and switches the basic display adapter off, so that GPUI (which renders on the
//! first DXGI adapter) uses the GPU.
//!
//! # Self-destruct
//!
//! Every builder's shutdown behaviour is `terminate`, and its user data installs a guard that
//! survives reboots: an enabled systemd timer (Linux) or a SYSTEM scheduled task with a startup
//! trigger and an unlimited one-minute repetition (Windows). Every minute the guard powers the
//! instance off when
//!
//! - its deadline has passed: the instance's `ExpiresAt` tag (read from instance metadata, so
//!   it is set at launch and never stale in an image), but never later than
//!   [`MAX_LIFETIME_MINUTES`] after boot, because the tag comes from the launching PC's clock;
//!   or
//! - [`IDLE_MINUTES`] have passed since the last command ended (or since boot) and no command
//!   is running: a running command is a marker younger than [`MAX_JOB_MINUTES`].
//!
//! As a backstop in case the guard cannot run, the system's own shutdown timer is set for the
//! same deadline: once by the Linux user data (`shutdown -P +<minutes>`), and on Windows by the
//! user data and by the guard at every start (`shutdown /s /t <seconds>`; Windows refuses a
//! second pending shutdown, so the guard cancels the pending one before its own).
//!
//! A command stops at its timeout (the Linux `timeout` wrapper, the Windows task's time
//! limit); SSM's own limit is [`SSM_GRACE_SECS`] longer, so the job's cleanup always runs. SSM
//! restarts an instance whose script exits with 194 (Linux) or 3010 (Windows); jobs report
//! those statuses to SSM as 1 and keep the true status in their `exit-code` result file.

use anyhow::{Context as _, bail};
use sha2::{Digest as _, Sha256};

use super::{Os, pins};

/// The pinned libghostty-vt build: the stamps a bake checks (the file `cargo xtask vt` and the
/// `console-terminal` build script include too).
#[path = "../../../crates/console-terminal/vt_pin.rs"]
#[allow(dead_code, clippy::duplicate_mod)]
mod vt_pin;

pub mod fresh;
pub mod trial;

/// A builder powers itself off after this long without a running command.
pub const IDLE_MINUTES: u32 = 20;

/// The default and largest lifetime of a builder.
pub const MAX_LIFETIME_MINUTES: u32 = 180;

/// The smallest lifetime `remote launch` accepts (for testing the self-destruct).
pub const MIN_LIFETIME_MINUTES: u32 = 10;

/// The longest command timeout (`remote run --timeout`, the image bake).
pub const MAX_TIMEOUT_MINUTES: u32 = 150;

/// A running-command marker older than this was left by a killed job and no longer keeps a
/// builder awake: the longest command timeout plus the lease margin.
pub const MAX_JOB_MINUTES: u32 = MAX_TIMEOUT_MINUTES + 15;

/// SSM's execution timeout exceeds the command timeout by this much, so the job's own cleanup
/// (unregistering the Windows task, uploading, deleting) always runs.
pub const SSM_GRACE_SECS: u64 = 5 * 60;

/// The PATH of root's part of a Linux job and of the guard: system directories only. The bake
/// fails if `runner` can write to any of them; `/opt/cargo/bin` is only in the PATH of the
/// user's command.
pub const LINUX_ROOT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The developer cache of a Linux image (`CONSOLE_DEV_CACHE` of every job): libghostty-vt as
/// `cargo xtask vt` builds it. Owned by root, read-only for `runner`.
pub const LINUX_DEV_CACHE: &str = "/opt/console-dev";

/// The developer cache of the Windows image (`CONSOLE_DEV_CACHE` of every job): the pinned
/// ConPTY pair (`cargo xtask conpty`) and libghostty-vt (`cargo xtask vt`). SYSTEM and
/// Administrators may change it; `console-runner` may read it.
pub const WINDOWS_DEV_CACHE: &str = r"C:\console-dev";

/// The parent of the runs' directories on a Linux builder (root's): each run gets a new one,
/// named after the run.
pub const LINUX_RUNS: &str = "/var/console/runs";

/// The parent of the runs' directories on a Windows builder (SYSTEM's): each run gets a new one,
/// named after the run, which the user's next run deletes.
pub const WINDOWS_RUNS: &str = r"C:\r";

/// The parent of the directories with the two files SYSTEM reads of each Windows run.
pub const WINDOWS_RUN_FILES: &str = r"C:\console\runs";

/// Where root mounts the scratch volume of `remote run --scratch-volume` on Linux; the run's
/// directory on it is `<mount>/<run>`.
pub const LINUX_SCRATCH_MOUNT: &str = "/mnt/console-scratch";

/// The drive letter SYSTEM gives the scratch volume of `remote run --scratch-volume` on
/// Windows; the run's directory on it is `S:\<run>`.
pub const WINDOWS_SCRATCH_DRIVE: char = 'S';

/// The largest scratch volume a run may ask for, in GiB.
pub const MAX_SCRATCH_GIB: u32 = 200;

/// The variable that names a run's directory on its scratch volume, in the command's
/// environment.
pub const SCRATCH_DIR_VAR: &str = "CONSOLE_SCRATCH_DIR";

/// The run's directory on its scratch volume.
pub fn scratch_dir(os: Os, run_id: &str) -> String {
    if os.is_windows() {
        format!(r"{WINDOWS_SCRATCH_DRIVE}:\{run_id}")
    } else {
        format!("{LINUX_SCRATCH_MOUNT}/{run_id}")
    }
}

/// A Windows job reports a builder with less free disk than this (GiB) on a line starting with
/// [`BUILDER_FULL`]; the run's client then retires it (no later run takes it).
pub const MIN_FREE_GIB: u32 = 30;

/// The start of the line with which a Windows job reports a builder whose disk is nearly full.
pub const BUILDER_FULL: &str = "== builder full:";

/// The start of the line with which a job reports that AWS is reclaiming its spot builder (the
/// interruption notice in instance metadata). The shutdown ends the build (Windows: the task,
/// with result 0x00041306), and SSM may still deliver the job's own failure before the instance
/// is gone; the run's client then retries on a new builder, as for a vanished one.
pub const BUILDER_LOST: &str = "== builder lost:";

/// The libghostty-vt builds an image carries (spec §13.5 targets the builder compiles for).
pub fn vt_targets(os: Os) -> &'static [&'static str] {
    match os {
        Os::LinuxArm64 | Os::LinuxX64 => &["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"],
        // aarch64: the §13.5 compile check (`check --target aarch64-pc-windows-msvc`) links it.
        Os::Windows => &["x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"],
    }
}

/// GPUI's Linux build dependencies (spec §8.1: the Vulkan renderer, the Wayland and X11
/// backends, fontconfig and FreeType text): what the pinned GPUI's `-sys` crates link or load.
/// Checked by building `console-ui` on the image.
pub const GPUI_LINUX_PACKAGES: &[&str] = &[
    "libfontconfig-dev",
    "libfreetype-dev",
    "libwayland-dev",
    "libxkbcommon-dev",
    "libxkbcommon-x11-dev",
    "libx11-dev",
    "libx11-xcb-dev",
    "libxcb1-dev",
    "libvulkan-dev",
    "libvulkan1",
];

/// What a Linux desktop run needs (see "Desktop builders"): the X server in memory and a
/// headless Wayland compositor with their input and screenshot tools, Mesa's software Vulkan
/// (lavapipe) and `vulkaninfo`, the D-Bus session and user manager buses with AT-SPI and its
/// command-line client (`gdbus`), the IBus input method with Mozc (Japanese, Spike I), and fonts
/// for CJK text and emoji.
pub const LINUX_DESKTOP_PACKAGES: &[&str] = &[
    "xvfb",
    "x11-utils",
    "xdotool",
    "imagemagick",
    "sway",
    "wtype",
    "grim",
    "mesa-vulkan-drivers",
    "vulkan-tools",
    "dbus",
    "dbus-user-session",
    "at-spi2-core",
    "libglib2.0-bin",
    "ibus",
    "ibus-mozc",
    "fonts-noto-cjk",
    "fonts-noto-color-emoji",
];

/// The Linux image's checks of the desktop runs' tools, as the runs use them (bash, as root, with
/// the user `runner`): an X server in memory that xdotool and ImageMagick reach, lavapipe as a
/// Vulkan device on it, a headless sway as `runner` that grim captures, and the programs' answers.
/// Every check says which check failed and why. The bake runs it; on a builder with the packages
/// it runs on its own (`bash xtask/src/remote/scripts/linux_desktop_check.sh`).
pub const LINUX_DESKTOP_CHECK: &str = include_str!("scripts/linux_desktop_check.sh");

/// The programs of the acceptance scenarios on Linux (spec §18: Neovim for D, Python for E),
/// and the library PowerShell (installed from its pinned release, not a package) needs.
pub const LINUX_SCENARIO_PACKAGES: &[&str] = &["neovim", "python3", "libicu74"];

/// The input methods and keyboard layouts in `console-runner`'s language list on the Windows
/// image (Spike I, spec §19.2): (language tag, input method as Windows names it:
/// `<LANGID>:<KLID>` for a layout, `<LANGID>:{TIP}{profile}` for an IME). English (US) comes
/// first and stays the display language. German, Polish (Programmers), and Swedish are layouts
/// with AltGr; Japanese, Simplified Chinese (Pinyin), and Korean are the Microsoft IMEs, which
/// Windows Server 2025 ships (the bake checks that each one is registered).
pub const INPUT_METHODS: &[(&str, &str)] = &[
    ("de-DE", "0407:00000407"),
    ("pl-PL", "0415:00000415"),
    ("sv-SE", "041D:0000041D"),
    ("ja-JP", "0411:{03B5835F-F03C-411B-9CE2-AA23E1171E36}{A76C93D9-5523-4E90-AAFA-4DB112F9AC76}"),
    (
        "zh-Hans-CN",
        "0804:{81D4E9C9-1D3B-41BC-9E6C-4B40BF79E35E}{FA550B04-5AD7-411F-A5AC-CA038EC515D7}",
    ),
    ("ko-KR", "0412:{A028AE76-01B1-46C2-99C4-ACD9858AE02F}{B5FE1F02-D5F2-4445-9C03-C568F23C99A1}"),
];

/// The options of python.org's installer in the bake: for all users, on the machine Path (a
/// shell session finds `python` by name, Scenario E), nothing else (no launcher, tests,
/// documentation, Tcl/Tk, shortcuts, or file associations).
fn python_args() -> Vec<String> {
    [
        "/quiet",
        "InstallAllUsers=1",
        "PrependPath=1",
        "Include_launcher=0",
        "Include_test=0",
        "Include_doc=0",
        "Include_tcltk=0",
        "Shortcuts=0",
        "AssociateFiles=0",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// What a Windows builder reads once at every boot, in this order, [`HYDRATE_READERS`] trees
/// at a time, as SYSTEM in the background (see "Hydration at boot"): what a shell starts first
/// (Windows PowerShell, its engine assembly, PSReadLine, PowerShell 7), the Rust toolchain, Git
/// (with Git Bash), Neovim, Python, and last the other Windows PowerShell modules (the largest
/// and least used tree: 689 MiB in 4,019 files on the builders).
/// Only trees console-runner cannot write: the bake checks each one and leaves out one it could
/// (none is expected).
pub fn hydrate_trees() -> Vec<String> {
    let python = pins::for_os(Os::Windows).windows.map(|w| pins::python_home(w.python.version));
    [
        r"%SystemRoot%\System32\WindowsPowerShell",
        r"%SystemRoot%\Microsoft.NET\assembly\GAC_MSIL\System.Management.Automation",
        r"C:\Program Files\WindowsPowerShell\Modules\PSReadLine",
        r"C:\Program Files\PowerShell",
        r"C:\rust\rustup",
        r"C:\rust\cargo\bin",
        r"C:\Program Files\Git",
        r"C:\Program Files\Neovim",
        // The windows-wsl image only (the bake leaves out a tree that does not exist).
        r"C:\Program Files\WSL",
    ]
    .into_iter()
    .map(str::to_string)
    .chain(python)
    .chain([r"C:\Program Files\WindowsPowerShell".to_string()])
    .collect()
}

/// How many trees the hydration reads at once. Each reader waits for the network fetch of one
/// block at a time, so several overlap their waits; on new builders four and six readers
/// reached about the same total rate (a few MiB/s, shared with the run's own first reads), and
/// the order of [`hydrate_trees`] decides what is ready first.
pub const HYDRATE_READERS: u32 = 6;

/// A desktop job saves a screenshot of the desktop this often (seconds), when it changed.
pub const SCREENSHOT_EVERY_SECS: u32 = 5;

/// The most screenshots one desktop job saves.
pub const SCREENSHOT_MAX: u32 = 100;

/// The desktop a run's command runs in (`remote run --desktop`). The command finds its kind in
/// [`DESKTOP_VAR`] and the directory the screenshots go to in [`SCREENSHOTS_VAR`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Desktop {
    /// Windows: the standard user's interactive session on a desktop builder.
    Windows,
    /// Linux: an X server in memory (Xvfb), in a D-Bus session of the run's own with the AT-SPI
    /// bus switched on, rendered by Mesa's software Vulkan (lavapipe).
    X11,
    /// Linux: a headless sway (Wayland, pixman renderer), otherwise as [`Desktop::X11`].
    Sway,
}

impl Desktop {
    /// The value of [`DESKTOP_VAR`].
    pub fn name(self) -> &'static str {
        match self {
            Desktop::Windows => "windows",
            Desktop::X11 => "x11",
            Desktop::Sway => "sway",
        }
    }
}

/// The variable that tells a desktop run's command which desktop it runs in ([`Desktop::name`]);
/// unset outside desktop runs. Tests that open windows run only where it is set.
pub const DESKTOP_VAR: &str = "CONSOLE_DESKTOP";

/// The variable that names the directory a desktop run's screenshots go to (`screenshots/` of
/// the results); a command may save named screenshots there too.
pub const SCREENSHOTS_VAR: &str = "CONSOLE_SCREENSHOTS";

/// The X display of a Linux desktop run (the builder serves that run alone).
pub const LINUX_X_DISPLAY: &str = ":99";

/// The size of a Linux desktop run's screen.
pub const LINUX_SCREEN: (u32, u32) = (1920, 1080);

/// The WSL distribution a `--wsl` run imports for its standard user (Scenario P's "Ubuntu").
pub const WSL_DISTRO: &str = "Ubuntu";

/// The default user of [`WSL_DISTRO`]: not root, without sudo, like `runner` on Linux builders.
pub const WSL_USER: &str = "runner";

/// The variable that names [`WSL_DISTRO`] to a `--wsl` run's command.
pub const WSL_DISTRO_VAR: &str = "CONSOLE_WSL_DISTRO";

/// Where the `windows-wsl` image keeps the pinned Ubuntu root file system each `--wsl` run
/// imports: in the developer cache, read-only for `console-runner`.
pub const WSL_ROOTFS: &str = r"C:\console-dev\wsl\ubuntu-24.04-rootfs.tar.gz";

/// `wsl.exe` of the pinned WSL package (`Program Files`: only SYSTEM, TrustedInstaller, and
/// Administrators may change it).
pub const WSL_EXE: &str = r"C:\Program Files\WSL\wsl.exe";

/// The Windows features WSL2 needs; the `windows-wsl` bake enables them and restarts once.
pub const WSL_FEATURES: &[&str] = &["Microsoft-Windows-Subsystem-Linux", "VirtualMachinePlatform"];

/// Where a GPU builder's user data gets the NVIDIA driver (see "GPU builders" in the module
/// documentation): the copy of [`pins::NVIDIA_GRID`] in the farm's bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuDriver<'a> {
    /// `s3://<bucket>/bundles/…`.
    pub url: &'a str,
    /// The bucket's region.
    pub region: &'a str,
    /// The size in bytes the builder checks.
    pub size: u64,
    /// The lowercase hex SHA-256 the builder checks before it runs the installer.
    pub sha256: &'a str,
}

/// How long one desktop probe waits for the user's desktop session (seconds).
const DESKTOP_PROBE_WAIT_SECS: u32 = 120;

/// The Rust toolchain of `rust-toolchain.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toolchain {
    /// `channel`, for example `1.97.1`.
    pub channel: String,
    /// `components`.
    pub components: Vec<String>,
    /// `targets`.
    pub targets: Vec<String>,
}

impl Toolchain {
    /// Parses `rust-toolchain.toml`. Names are restricted to `[a-z0-9._-]`.
    pub fn parse(text: &str) -> anyhow::Result<Toolchain> {
        let table: toml::Table = text.parse()?;
        let section = table.get("toolchain").and_then(|v| v.as_table()).context("[toolchain]")?;
        let channel = section.get("channel").and_then(|v| v.as_str()).context("channel")?;
        let list = |key: &str| -> Vec<String> {
            section
                .get(key)
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        let toolchain = Toolchain {
            channel: channel.to_string(),
            components: list("components"),
            targets: list("targets"),
        };
        let names = std::iter::once(&toolchain.channel)
            .chain(&toolchain.components)
            .chain(&toolchain.targets);
        for name in names {
            let plain =
                name.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'));
            if name.is_empty() || !plain {
                bail!("unexpected name `{name}` in rust-toolchain.toml");
            }
        }
        Ok(toolchain)
    }

    /// The targets an image for `os` installs: the toolchain file's targets plus the spec
    /// §13.5 targets that OS builds, without the host.
    pub fn targets_for(&self, os: Os) -> Vec<String> {
        let (host, extra): (&str, &[&str]) = match os {
            Os::LinuxArm64 => (
                "aarch64-unknown-linux-gnu",
                &[
                    "x86_64-unknown-linux-gnu",
                    "aarch64-unknown-linux-musl",
                    "x86_64-unknown-linux-musl",
                ],
            ),
            Os::LinuxX64 => (
                "x86_64-unknown-linux-gnu",
                &[
                    "aarch64-unknown-linux-gnu",
                    "x86_64-unknown-linux-musl",
                    "aarch64-unknown-linux-musl",
                ],
            ),
            // The musl targets: the WSL agent, a static Linux binary the Windows session host
            // installs into a distribution (spec §13.5, `apps/console-wsl-agent`).
            Os::Windows => (
                "x86_64-pc-windows-msvc",
                &[
                    "aarch64-pc-windows-msvc",
                    "x86_64-unknown-linux-musl",
                    "aarch64-unknown-linux-musl",
                ],
            ),
        };
        let mut targets: Vec<String> = Vec::new();
        for target in extra.iter().map(|t| t.to_string()).chain(self.targets.iter().cloned()) {
            if target != host && !targets.contains(&target) {
                targets.push(target);
            }
        }
        targets
    }
}

/// Quotes `text` as one bash word.
pub fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Quotes `text` as one PowerShell single-quoted string (PowerShell also treats the typographic
/// single quotes as quote characters, so they are doubled too).
pub fn ps_quote(text: &str) -> String {
    let mut quoted = String::from("'");
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

/// A PowerShell array literal of quoted strings.
fn ps_array(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|s| ps_quote(s)).collect();
    format!("@({})", quoted.join(", "))
}

/// A PowerShell array literal of two-string arrays (`@(@('a', 'b'), @('c', 'd'))`).
fn ps_pairs(pairs: &[(&str, &str)]) -> String {
    let items: Vec<String> =
        pairs.iter().map(|(a, b)| format!("@({}, {})", ps_quote(a), ps_quote(b))).collect();
    format!("@({})", items.join(", "))
}

/// A PowerShell array literal of string arrays (`@(@('a', 'b'), @('c', 'd'))`). A single row
/// is written `@(,@('a', 'b'))`: without the comma, `@()` would return the row itself.
fn ps_array_of_arrays(rows: &[Vec<String>]) -> String {
    let items: Vec<String> = rows.iter().map(|row| ps_array(row)).collect();
    if items.len() == 1 { format!("@(,{})", items[0]) } else { format!("@({})", items.join(", ")) }
}

/// Rejects cargo arguments that cannot be passed to the builder unchanged: none at all, line
/// breaks or NUL anywhere, and on Windows a double quote (Windows PowerShell 5.1 does not
/// pass embedded double quotes to native programs intact).
pub fn check_args(os: Os, args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("no cargo arguments after `--`".into());
    }
    for arg in args {
        if arg.contains(['\n', '\r', '\0']) {
            return Err(format!("argument {arg:?} contains a line break or NUL"));
        }
        if os.is_windows() && arg.contains('"') {
            return Err(format!("argument {arg:?}: double quotes cannot be passed on Windows"));
        }
    }
    Ok(())
}

/// Replaces each `@NAME@` of `template` in one pass: substituted values are copied verbatim
/// and never scanned again. Unknown names stay (the tests check that none is left).
fn fill(template: &str, values: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(at) = rest.find('@') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let len = after.bytes().take_while(|b| b.is_ascii_uppercase() || *b == b'_').count();
        if len > 0
            && after.as_bytes().get(len) == Some(&b'@')
            && let Some((_, value)) = values.iter().find(|(name, _)| *name == &after[..len])
        {
            out.push_str(value);
            rest = &after[len + 1..];
            continue;
        }
        out.push('@');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The first `@NAME@` left in `script`, if any (a placeholder [`fill`] had no value for).
fn left_placeholder(script: &str) -> Option<String> {
    script.match_indices('@').find_map(|(i, _)| {
        let name: String =
            script[i + 1..].chars().take_while(|c| c.is_ascii_uppercase() || *c == '_').collect();
        (!name.is_empty() && script[i + 1 + name.len()..].starts_with('@')).then_some(name)
    })
}

/// User data: installs the guard (see "Self-destruct" in the module documentation) and, for a
/// Windows desktop builder (`desktop`), sets up the auto-logon and restarts once (see "Desktop
/// builders"); a GPU desktop builder (`gpu`) installs the NVIDIA driver before that restart (see
/// "GPU builders"). The guard holds no instance-specific value, so an image baked from a
/// builder carries a guard that is correct for every instance launched from it. A Linux
/// builder's desktop is made by its job, not its user data.
pub fn user_data(os: Os, desktop: bool, gpu: Option<&GpuDriver<'_>>) -> String {
    let desktop_setup = if desktop && os.is_windows() {
        let driver = gpu.map_or_else(String::new, |driver| {
            fill(
                WINDOWS_GPU_SETUP,
                &[
                    ("DRIVER_URL", ps_quote(driver.url)),
                    ("REGION", ps_quote(driver.region)),
                    ("DRIVER_SIZE", driver.size.to_string()),
                    ("DRIVER_SHA", driver.sha256.to_string()),
                ],
            )
        });
        driver + &fill(WINDOWS_DESKTOP_SETUP, &[("NEW_PASSWORD", PS_NEW_PASSWORD.to_string())])
    } else {
        String::new()
    };
    let values = [
        ("FALLBACK_MIN", MAX_LIFETIME_MINUTES.to_string()),
        ("IDLE_MIN", IDLE_MINUTES.to_string()),
        ("IDLE_SECS", (IDLE_MINUTES * 60).to_string()),
        ("MAX_JOB_MIN", MAX_JOB_MINUTES.to_string()),
        ("ROOT_PATH", LINUX_ROOT_PATH.to_string()),
        ("DESKTOP_SETUP", desktop_setup),
    ];
    fill(if os.is_windows() { WINDOWS_USER_DATA } else { LINUX_USER_DATA }, &values)
}

/// The line before the kept content in the output of [`read_kept`].
pub const KEPT_BEGIN: &str = "== kept begin";

/// The line after the kept content in the output of [`read_kept`].
pub const KEPT_END: &str = "== kept end";

/// A short SYSTEM script (Windows) that prints what a job kept for `run_id`
/// (`C:\console\kept\<run>`, which only SYSTEM and Administrators may write) between
/// [`KEPT_BEGIN`] and [`KEPT_END`], then deletes it. Its output is read with
/// `get-command-invocation`: SSM's own report of that command on that instance, which no other
/// builder can write (unlike the bucket and the log group).
pub fn read_kept(run_id: &str) -> String {
    fill(
        r##"$ErrorActionPreference = 'Stop'
$path = Join-Path 'C:\console\kept' @RUN@
$text = [System.IO.File]::ReadAllText($path, (New-Object System.Text.UTF8Encoding $false))
[System.IO.File]::Delete($path)
Write-Output '@BEGIN@'
Write-Output $text.TrimEnd("`r", "`n")
Write-Output '@END@'
"##,
        &[
            ("RUN", ps_quote(run_id)),
            ("BEGIN", KEPT_BEGIN.to_string()),
            ("END", KEPT_END.to_string()),
        ],
    )
}

/// The desktop probe (SYSTEM, through SSM): exits 0 once `console-runner`'s desktop session
/// exists (waiting up to two minutes), 1 if it does not exist yet, 2 if the auto-logon setup of
/// the user data failed (its error is printed).
pub fn desktop_probe() -> String {
    fill(
        WINDOWS_DESKTOP_PROBE,
        &[
            ("DESKTOP_SESSION", PS_DESKTOP_SESSION.to_string()),
            ("WAIT_SECS", DESKTOP_PROBE_WAIT_SECS.to_string()),
        ],
    )
}

/// The program a run's job starts with the user's arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Program {
    /// `cargo <args>`.
    Cargo,
    /// `cargo-nextest <args>`, run directly rather than through `cargo` (`--direct-nextest`).
    Nextest,
}

impl Program {
    /// The program's name, as the job log shows it.
    pub fn name(self) -> &'static str {
        match self {
            Program::Cargo => "cargo",
            Program::Nextest => "cargo-nextest",
        }
    }

    /// The program's full path on a builder of `os`: the toolchain's `bin` directory, which
    /// only root/SYSTEM may change.
    pub fn path(self, os: Os) -> String {
        if os.is_windows() {
            format!(r"C:\rust\cargo\bin\{}.exe", self.name())
        } else {
            format!("/opt/cargo/bin/{}", self.name())
        }
    }
}

/// One run's job.
pub struct Job<'a> {
    /// Builder OS.
    pub os: Os,
    /// Run ID (names the bundle and the results prefix).
    pub run_id: &'a str,
    /// Project bucket.
    pub bucket: &'a str,
    /// Region of the bucket.
    pub region: &'a str,
    /// The program of the run's command.
    pub program: Program,
    /// Arguments of the program, checked with [`check_args`].
    pub cargo_args: &'a [String],
    /// Arguments of a `cargo` command run before it (empty: none), checked with
    /// [`check_args`].
    pub prepare: &'a [String],
    /// Run as root / SYSTEM instead of the builder's standard user.
    pub as_system: bool,
    /// Run in a desktop ([`Desktop`]; Windows: the standard user's session on a desktop
    /// builder, through an interactive task; Linux: one the job starts for the command) and
    /// save screenshots of it.
    pub desktop: Option<Desktop>,
    /// Linux: the standard user gets a systemd user manager for the run (`loginctl
    /// enable-linger`), and the command its runtime directory and D-Bus session bus.
    pub user_manager: bool,
    /// Windows: before the command, the standard user imports a fresh [`WSL_DISTRO`] (the
    /// `windows-wsl` image; see "WSL builders" in the module documentation).
    pub wsl: bool,
    /// The command timeout; on Windows also the limit of the user's scheduled task.
    pub timeout_minutes: u32,
    /// The builder has a scratch volume of this many GiB (`--scratch-volume`): the job formats
    /// and mounts it before the command and names the run's directory on it in
    /// [`SCRATCH_DIR_VAR`] (see "Scratch volume" in the module documentation).
    pub scratch_gib: Option<u32>,
}

/// PowerShell's `$true` or `$false`.
fn ps_bool(value: bool) -> String {
    if value { "$true" } else { "$false" }.to_string()
}

/// The job script: end every process of the standard user, fetch the bundle into a fresh
/// clone, ask nextest for JUnit, run `cargo <args>` with sccache as the builder's standard
/// user, upload the results, clean up, and exit with cargo's status.
pub fn job(job: &Job<'_>) -> String {
    let cache_prefix = format!("cache/{}/", job.os.name());
    let sccache_port = if job.as_system { "4227" } else { "4226" };
    let direct = job.program == Program::Nextest;
    let scratch_dir = scratch_dir(job.os, job.run_id);
    // The disk's size in bytes, which is how the job tells the scratch volume from the others.
    let scratch_values = |gib: u32, dir: String| {
        [
            ("SCRATCH_GIB", gib.to_string()),
            ("SCRATCH_BYTES", (u64::from(gib) << 30).to_string()),
            ("SCRATCH_DIR", dir),
        ]
    };
    if job.os.is_windows() {
        let common = [
            ("RUN", ps_quote(job.run_id)),
            ("RUN_DIR", ps_quote(&format!(r"{WINDOWS_RUNS}\{}", job.run_id))),
            ("RUN_FILES", ps_quote(&format!(r"{WINDOWS_RUN_FILES}\{}", job.run_id))),
            ("DESKTOP", ps_bool(job.desktop.is_some())),
        ];
        let mut body_values = common.to_vec();
        let wsl_values = [
            ("WSL_EXE", ps_quote(WSL_EXE)),
            ("DISTRO", ps_quote(WSL_DISTRO)),
            ("ROOTFS", ps_quote(WSL_ROOTFS)),
            ("WSL_USER", WSL_USER.to_string()),
            ("DISTRO_VAR", WSL_DISTRO_VAR.to_string()),
        ];
        body_values.extend([
            ("WSL", ps_bool(job.wsl)),
            ("WSL_SETUP", if job.wsl { fill(PS_WSL_SETUP, &wsl_values) } else { String::new() }),
            ("WSL_EXE", ps_quote(WSL_EXE)),
            ("DESKTOP_VAR", DESKTOP_VAR.to_string()),
            ("SCREENSHOTS_VAR", SCREENSHOTS_VAR.to_string()),
            ("DESKTOP_NAME", ps_quote(Desktop::Windows.name())),
            ("BUCKET", ps_quote(job.bucket)),
            ("REGION", ps_quote(job.region)),
            ("CACHE_PREFIX", ps_quote(&cache_prefix)),
            ("SCCACHE_PORT", ps_quote(sccache_port)),
            ("DEV_CACHE", ps_quote(WINDOWS_DEV_CACHE)),
            ("REQUIRE_DETACHMENT", ps_bool(direct)),
            ("SHOT_EVERY", SCREENSHOT_EVERY_SECS.to_string()),
            ("SHOT_MAX", SCREENSHOT_MAX.to_string()),
            ("CARGO_ARGS", ps_array(job.cargo_args)),
            ("PREPARE_ARGS", ps_array(job.prepare)),
            ("PROGRAM", ps_quote(&job.program.path(job.os))),
            ("PROGRAM_NAME", job.program.name().to_string()),
            ("AS_USER", ps_bool(!job.as_system)),
            ("SCREEN_LOOP", PS_SCREEN_LOOP.to_string()),
            ("FINISH_RUN", PS_FINISH_RUN.to_string()),
            (
                "SCRATCH_ENV",
                job.scratch_gib.map_or_else(String::new, |_| {
                    format!("$env:{SCRATCH_DIR_VAR} = {}", ps_quote(&scratch_dir))
                }),
            ),
        ]);
        let mut values = common.to_vec();
        values.extend([
            (
                "SCRATCH_VOLUME",
                job.scratch_gib.map_or_else(String::new, |gib| {
                    let mut scratch = scratch_values(gib, ps_quote(&scratch_dir)).to_vec();
                    scratch.push(("SCRATCH_DRIVE", WINDOWS_SCRATCH_DRIVE.to_string()));
                    fill(PS_SCRATCH_VOLUME, &scratch)
                }),
            ),
            ("AS_SYSTEM", ps_bool(job.as_system)),
            ("KEEP", ps_quote("")),
            ("TIMEOUT_MIN", job.timeout_minutes.to_string()),
            ("MIN_FREE_GIB", MIN_FREE_GIB.to_string()),
            ("BUILDER_FULL", BUILDER_FULL.to_string()),
            ("BUILDER_LOST", BUILDER_LOST.to_string()),
            ("STOP_RUNNER", PS_STOP_RUNNER.to_string()),
            ("RUN_FILE", PS_RUN_FILE.to_string()),
            ("DESKTOP_SESSION", PS_DESKTOP_SESSION.to_string()),
            ("NEW_PASSWORD", PS_NEW_PASSWORD.to_string()),
            ("BODY", fill(WINDOWS_JOB_BODY, &body_values)),
        ]);
        fill(WINDOWS_JOB, &values)
    } else {
        let quoted: Vec<String> = job.cargo_args.iter().map(|a| sh_quote(a)).collect();
        let prepare: Vec<String> = job.prepare.iter().map(|a| sh_quote(a)).collect();
        let as_user = if job.as_system { "" } else { "sudo -u runner -H" };
        let detachment = if direct { "CONSOLE_REQUIRE_DETACHMENT=1" } else { "" };
        let user_manager = if job.user_manager { SH_USER_MANAGER } else { "" };
        let desktop = match job.desktop {
            Some(desktop @ (Desktop::X11 | Desktop::Sway)) => {
                let (width, height) = LINUX_SCREEN;
                let session = [
                    ("X_DISPLAY", LINUX_X_DISPLAY.to_string()),
                    ("SCREEN", format!("{width}x{height}")),
                    ("SHOT_EVERY", SCREENSHOT_EVERY_SECS.to_string()),
                    ("SHOT_MAX", SCREENSHOT_MAX.to_string()),
                    ("DESKTOP_VAR", DESKTOP_VAR.to_string()),
                    ("SCREENSHOTS_VAR", SCREENSHOTS_VAR.to_string()),
                ];
                fill(
                    SH_DESKTOP,
                    &[
                        ("DESKTOP_SESSION", fill(SH_DESKTOP_SESSION, &session)),
                        ("MODE", desktop.name().to_string()),
                    ],
                )
            }
            Some(Desktop::Windows) | None => String::new(),
        };
        let values = [
            ("RUN", sh_quote(job.run_id)),
            ("BUCKET", sh_quote(job.bucket)),
            ("REGION", sh_quote(job.region)),
            ("CACHE_PREFIX", sh_quote(&cache_prefix)),
            ("SCCACHE_PORT", sccache_port.to_string()),
            ("RUNS", LINUX_RUNS.to_string()),
            ("BUILDER_LOST", BUILDER_LOST.to_string()),
            ("AS_USER", as_user.to_string()),
            ("ROOT_PATH", LINUX_ROOT_PATH.to_string()),
            ("DEV_CACHE", LINUX_DEV_CACHE.to_string()),
            ("DETACHMENT", detachment.to_string()),
            ("TIMEOUT_SECS", (u64::from(job.timeout_minutes) * 60).to_string()),
            ("CARGO_ARGS", quoted.join(" ")),
            ("PREPARE_ARGS", prepare.join(" ")),
            ("PROGRAM", job.program.path(job.os)),
            ("PROGRAM_NAME", job.program.name().to_string()),
            ("STOP_RUNNER", SH_STOP_RUNNER.to_string()),
            (
                "SCRATCH_VOLUME",
                job.scratch_gib.map_or_else(String::new, |gib| {
                    let mut scratch = scratch_values(gib, sh_quote(&scratch_dir)).to_vec();
                    scratch.push(("SCRATCH_MOUNT", sh_quote(LINUX_SCRATCH_MOUNT)));
                    scratch.push(("SCRATCH_VAR", SCRATCH_DIR_VAR.to_string()));
                    fill(SH_SCRATCH_VOLUME, &scratch)
                }),
            ),
            ("USER_MANAGER", user_manager.to_string()),
            ("DESKTOP", desktop),
        ];
        wrap_bash(&format!("job-{}", job.run_id), &fill(LINUX_JOB, &values))
    }
}

/// Where a bake gets the checkout it builds the image's libraries from.
pub struct Source<'a> {
    /// Project bucket.
    pub bucket: &'a str,
    /// Region of the bucket.
    pub region: &'a str,
    /// Object key of the bundle of `HEAD` (`bundles/<bake>.bundle`).
    pub bundle: &'a str,
    /// Short commit ID of `HEAD` (for the log and the image's tags).
    pub commit: &'a str,
}

/// SHA-256 of `bytes`, in lowercase hex.
fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The libghostty-vt builds of an image, for its bake: (the library's directory below the
/// developer cache root, with `/` between its parts; SHA-256 of the stamp of the pinned inputs;
/// the static library's file name).
fn vt_libraries(os: Os) -> Vec<(String, String, &'static str)> {
    vt_targets(os)
        .iter()
        .map(|target| {
            let dir = vt_pin::lib_dir(std::path::Path::new(""), target);
            let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            (
                format!("vt/{name}"),
                sha256_hex(vt_pin::stamp_text(target).as_bytes()),
                vt_pin::static_lib_file(target),
            )
        })
        .collect()
}

/// The pinned ConPTY pair of the Windows image: (file below the developer cache root, with `\`
/// between its parts; its SHA-256), from `console_pty::pin`.
fn conpty_files() -> Vec<(String, &'static str)> {
    use console_pty::pin;
    let x64 = &pin::X64;
    [(pin::DLL_NAME, x64.dll_sha256), (pin::HOST_NAME, x64.host_sha256)]
        .into_iter()
        .map(|(file, sha)| (format!(r"conpty\{}\{}\{file}", pin::VERSION, x64.arch), sha))
        .collect()
}

/// The image bake: installs the pinned tools; has the standard user fetch the dependencies and
/// build the pinned libraries of `source`, then copies and checks them as root/SYSTEM; checks
/// what the user's builds can touch, and leaves the instance ready for `create-image`. For the
/// `windows-wsl` image (`wsl`) it also installs WSL and the Ubuntu root file system and ends by
/// restarting the instance; [`bake_wsl_finish`] then completes the bake (see "WSL builders").
pub fn bake(os: Os, toolchain: &Toolchain, source: &Source<'_>, wsl: bool) -> String {
    let pins = pins::for_os(os);
    let rustup = [
        vec!["-y", "--no-modify-path", "--profile", "minimal"],
        vec!["--default-toolchain", &toolchain.channel],
    ]
    .concat();
    let mut rustup: Vec<String> = rustup.into_iter().map(str::to_string).collect();
    if !toolchain.components.is_empty() {
        rustup.push("--component".into());
        rustup.push(toolchain.components.join(","));
    }
    let targets = toolchain.targets_for(os);
    if !targets.is_empty() {
        rustup.push("--target".into());
        rustup.push(targets.join(","));
    }
    let mut values = vec![
        ("TOOLCHAIN", toolchain.channel.clone()),
        ("AWS_VERSION", pins.aws_cli.version.to_string()),
        ("AWS_URL", pins.aws_cli.url.to_string()),
        ("AWS_SHA", pins.aws_cli.sha256.to_string()),
        ("RUSTUP_URL", pins.rustup_init.url.to_string()),
        ("RUSTUP_SHA", pins.rustup_init.sha256.to_string()),
        ("NEXTEST_URL", pins.nextest.url.to_string()),
        ("NEXTEST_SHA", pins.nextest.sha256.to_string()),
        ("DENY_URL", pins.deny.url.to_string()),
        ("DENY_SHA", pins.deny.sha256.to_string()),
        ("SCCACHE_URL", pins.sccache.url.to_string()),
        ("SCCACHE_SHA", pins.sccache.sha256.to_string()),
        ("COMMIT", source.commit.to_string()),
    ];
    let vt_args: Vec<String> = ["xtask", "vt"]
        .into_iter()
        .chain(vt_targets(os).iter().flat_map(|t| ["--target", t]))
        .map(str::to_string)
        .collect();
    match pins.windows {
        Some(windows) => {
            let pins::WindowsPins { git, pwsh, vs, neovim, python } = windows;
            let conpty = conpty_files();
            let conpty_pairs: Vec<(&str, &str)> =
                conpty.iter().map(|(file, sha)| (file.as_str(), *sha)).collect();
            let vt_rows: Vec<Vec<String>> = vt_libraries(os)
                .into_iter()
                .map(|(dir, stamp, lib)| vec![dir.replace('/', r"\"), stamp, lib.to_string()])
                .collect();
            let vs_args: Vec<String> = ["--quiet", "--wait", "--norestart", "--nocache"]
                .into_iter()
                .map(str::to_string)
                .chain(
                    pins::VS_COMPONENTS.iter().flat_map(|c| ["--add".to_string(), c.to_string()]),
                )
                .collect();
            values.extend([
                ("GIT_VERSION", git.version.to_string()),
                ("GIT_URL", git.url.to_string()),
                ("GIT_SHA", git.sha256.to_string()),
                ("PWSH_VERSION", pwsh.version.to_string()),
                ("PWSH_URL", pwsh.url.to_string()),
                ("PWSH_SHA", pwsh.sha256.to_string()),
                ("VS_VERSION", vs.version.to_string()),
                ("VS_URL", vs.url.to_string()),
                ("VS_SHA", vs.sha256.to_string()),
                ("VS_ARGS", ps_array(&vs_args)),
                ("NVIM_VERSION", neovim.version.to_string()),
                ("NVIM_URL", neovim.url.to_string()),
                ("NVIM_SHA", neovim.sha256.to_string()),
                ("PYTHON_VERSION", python.version.to_string()),
                ("PYTHON_URL", python.url.to_string()),
                ("PYTHON_SHA", python.sha256.to_string()),
                ("PYTHON_HOME", pins::python_home(python.version)),
                ("PYTHON_ARGS", ps_array(&python_args())),
                ("HYDRATE_TREES", ps_array(&hydrate_trees())),
                ("HYDRATE", fill(HYDRATE, &[("HYDRATE_READERS", HYDRATE_READERS.to_string())])),
                ("RUSTUP_ARGS", ps_array(&rustup)),
                ("BUNDLE_URL", ps_quote(&format!("s3://{}/{}", source.bucket, source.bundle))),
                ("REGION", ps_quote(source.region)),
                ("DEV_CACHE", ps_quote(WINDOWS_DEV_CACHE)),
                ("VT_ARGS", ps_array(&vt_args)),
                ("CONPTY_FILES", ps_pairs(&conpty_pairs)),
                ("VT_LIBRARIES", ps_array_of_arrays(&vt_rows)),
                ("INPUT_METHODS", ps_pairs(INPUT_METHODS)),
                ("STOP_RUNNER", PS_STOP_RUNNER.to_string()),
                ("RUN_FILE", PS_RUN_FILE.to_string()),
                ("NEW_PASSWORD", PS_NEW_PASSWORD.to_string()),
            ]);
            let wsl_values = [
                ("WSL_VERSION", pins::WSL.msi.version.to_string()),
                ("WSL_URL", pins::WSL.msi.url.to_string()),
                ("WSL_SHA", pins::WSL.msi.sha256.to_string()),
                ("ROOTFS_VERSION", pins::WSL.rootfs.version.to_string()),
                ("ROOTFS_URL", pins::WSL.rootfs.url.to_string()),
                ("ROOTFS_SHA", pins::WSL.rootfs.sha256.to_string()),
                ("ROOTFS", ps_quote(WSL_ROOTFS)),
                (
                    "FEATURES",
                    ps_array(&WSL_FEATURES.iter().map(|f| f.to_string()).collect::<Vec<_>>()),
                ),
            ];
            values.extend([
                (
                    "WSL_INSTALL",
                    if wsl { fill(PS_WSL_INSTALL, &wsl_values) } else { String::new() },
                ),
                (
                    "FINISH",
                    if wsl { PS_WSL_RESTART.to_string() } else { PS_BAKE_FINISH.to_string() },
                ),
            ]);
            fill(WINDOWS_BAKE, &values)
        }
        None => {
            let (cross_packages, cross_gcc, cross_target) = match os {
                Os::LinuxX64 => (
                    "gcc-aarch64-linux-gnu libc6-dev-arm64-cross",
                    "aarch64-linux-gnu-gcc",
                    "aarch64-unknown-linux-gnu",
                ),
                _ => (
                    "gcc-x86-64-linux-gnu libc6-dev-amd64-cross",
                    "x86_64-linux-gnu-gcc",
                    "x86_64-unknown-linux-gnu",
                ),
            };
            let quoted: Vec<String> = rustup.iter().map(|a| sh_quote(a)).collect();
            let vt: Vec<String> = vt_args.iter().map(|a| sh_quote(a)).collect();
            let installs: Vec<String> = vt_libraries(os)
                .into_iter()
                .map(|(dir, stamp, lib)| {
                    let name = dir.strip_prefix("vt/").unwrap_or(&dir).to_string();
                    format!("install_vt {} {} {}", sh_quote(&name), sh_quote(&stamp), sh_quote(lib))
                })
                .collect();
            let pwsh = pins.linux_pwsh.unwrap_or(pins::Download {
                name: "",
                version: "",
                url: "",
                sha256: "",
            });
            values.extend([
                ("ROOT_PATH", LINUX_ROOT_PATH.to_string()),
                ("CROSS_PACKAGES", cross_packages.to_string()),
                ("CROSS_GCC", cross_gcc.to_string()),
                ("CROSS_TARGET", cross_target.to_string()),
                ("GPUI_PACKAGES", GPUI_LINUX_PACKAGES.join(" ")),
                ("DESKTOP_PACKAGES", LINUX_DESKTOP_PACKAGES.join(" ")),
                ("DESKTOP_CHECK", LINUX_DESKTOP_CHECK.to_string()),
                (
                    "HYDRATE",
                    fill(
                        SH_HYDRATE,
                        &[
                            ("ROOT_PATH", LINUX_ROOT_PATH.to_string()),
                            ("TREES", LINUX_HYDRATE_TREES.join(" ")),
                        ],
                    ),
                ),
                ("SCENARIO_PACKAGES", LINUX_SCENARIO_PACKAGES.join(" ")),
                ("PWSH_VERSION", pwsh.version.to_string()),
                ("PWSH_URL", pwsh.url.to_string()),
                ("PWSH_SHA", pwsh.sha256.to_string()),
                ("RUSTUP_ARGS", quoted.join(" ")),
                ("BUNDLE_URL", sh_quote(&format!("s3://{}/{}", source.bucket, source.bundle))),
                ("REGION", sh_quote(source.region)),
                ("DEV_CACHE", LINUX_DEV_CACHE.to_string()),
                ("VT_ARGS", vt.join(" ")),
                ("VT_INSTALLS", installs.join("\n")),
                ("STOP_RUNNER", SH_STOP_RUNNER.to_string()),
            ]);
            wrap_bash("bake", &fill(LINUX_BAKE, &values))
        }
    }
}

/// The exit status of [`bake_wsl_restarted`] while the instance has not restarted since the first
/// part of the `windows-wsl` bake asked it to.
pub const NOT_RESTARTED: i32 = 75;

/// A short SYSTEM script for the `windows-wsl` bake: exits 0 once the instance has booted again
/// since the first part of the bake recorded its boot time ([`PS_WSL_RESTART`]), else
/// [`NOT_RESTARTED`].
pub fn bake_wsl_restarted() -> String {
    fill(
        r##"$ErrorActionPreference = 'Stop'
$before = (Get-Content -LiteralPath 'C:\console\bake-boot' -Raw).Trim()
$now = (Get-CimInstance -ClassName Win32_OperatingSystem).LastBootUpTime.ToUniversalTime().ToString('o')
if ($now -eq $before) { Write-Output "not restarted yet (booted $now)"; exit @NOT_RESTARTED@ }
Write-Output "restarted: booted $now, before $before"
"##,
        &[("NOT_RESTARTED", NOT_RESTARTED.to_string())],
    )
}

/// The second part of the `windows-wsl` bake, after the restart that turns the WSL features on:
/// checks that they are on and that the WSL package and the root file system are the pinned
/// ones, logs whether Windows' hypervisor started (nested virtualization), then leaves the
/// instance ready for `create-image` as the first part does for the other images.
pub fn bake_wsl_finish() -> String {
    fill(
        PS_WSL_FINISH,
        &[
            ("FEATURES", ps_array(&WSL_FEATURES.iter().map(|f| f.to_string()).collect::<Vec<_>>())),
            ("WSL_EXE", ps_quote(WSL_EXE)),
            ("WSL_VERSION", pins::WSL.msi.version.to_string()),
            ("ROOTFS", ps_quote(WSL_ROOTFS)),
            ("ROOTFS_SHA", pins::WSL.rootfs.sha256.to_string()),
            ("FINISH", PS_BAKE_FINISH.to_string()),
        ],
    )
}

/// `AWS-RunShellScript` runs its commands with `sh`; this writes the bash script to a file
/// through a quoted here-document (no expansion) and runs it with bash.
fn wrap_bash(name: &str, script: &str) -> String {
    format!(
        "mkdir -p /var/console\ncat > /var/console/{name}.sh <<'CONSOLE_SCRIPT_EOF'\n{script}\
         CONSOLE_SCRIPT_EOF\nexec bash /var/console/{name}.sh\n"
    )
}

const LINUX_USER_DATA: &str = r##"#!/bin/bash
# Console builder guard. The instance's shutdown behaviour is "terminate", so a power-off ends
# it. An enabled systemd timer (it survives reboots) runs the guard every minute.
export PATH=@ROOT_PATH@
mkdir -p /var/console/active
chmod 0755 /var/console /var/console/active
cat > /usr/local/sbin/console-guard <<'CONSOLE_GUARD_EOF'
#!/bin/bash
# Console builder guard, every minute (console-guard.timer), as root, with system tools only.
# 1. Lifetime: power off at this instance's ExpiresAt tag (instance metadata), but never later
#    than @FALLBACK_MIN@ minutes after boot (the tag comes from the launching PC's clock).
# 2. Idle: power off after @IDLE_MIN@ minutes without a running command. A running command is a
#    file in /var/console/active younger than @MAX_JOB_MIN@ minutes (older ones were left by
#    killed jobs).
# With the argument `backstop` (once, from the user data) it only sets the system's own
# shutdown timer for the same deadline, in case the guard cannot run.
export PATH=@ROOT_PATH@
now=$(date +%s)
boot=$(( now - $(cut -d. -f1 /proc/uptime) ))
deadline=$(( boot + @FALLBACK_MIN@ * 60 ))
token=$(curl -sf -m 5 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' \
  http://169.254.169.254/latest/api/token)
expires=$(curl -sf -m 5 -H "X-aws-ec2-metadata-token: $token" \
  http://169.254.169.254/latest/meta-data/tags/instance/ExpiresAt)
if [[ $expires =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ ]]; then
  tagged=$(date -d "$expires" +%s)
  if [ "$tagged" -lt "$deadline" ]; then deadline=$tagged; fi
fi
if [ "${1:-}" = backstop ]; then
  minutes=$(( (deadline - now + 59) / 60 ))
  if [ "$minutes" -lt 1 ]; then minutes=1; fi
  shutdown -P "+$minutes" 'console builder: lifetime backstop'
  exit
fi
if [ "$now" -ge "$deadline" ]; then shutdown -h now 'console builder: lifetime reached'; exit 0; fi
if [ -n "$(find /var/console/active -type f -mmin -@MAX_JOB_MIN@ 2>/dev/null)" ]; then exit 0; fi
last=$(stat -c %Y /var/console/last-activity 2>/dev/null || echo 0)
if [ "$last" -lt "$boot" ]; then last=$boot; fi
if [ $(( now - last )) -ge @IDLE_SECS@ ]; then shutdown -h now 'console builder: idle'; fi
CONSOLE_GUARD_EOF
chmod 0755 /usr/local/sbin/console-guard
cat > /etc/systemd/system/console-guard.service <<'CONSOLE_UNIT_EOF'
[Unit]
Description=Console builder guard (lifetime and idle)
[Service]
Type=oneshot
ExecStart=/usr/local/sbin/console-guard
CONSOLE_UNIT_EOF
cat > /etc/systemd/system/console-guard.timer <<'CONSOLE_UNIT_EOF'
[Unit]
Description=Console builder guard, every minute
[Timer]
OnBootSec=60
OnUnitActiveSec=60
AccuracySec=5
[Install]
WantedBy=timers.target
CONSOLE_UNIT_EOF
systemctl daemon-reload
systemctl enable --now console-guard.timer
/usr/local/sbin/console-guard backstop || echo 'warning: the backstop shutdown could not be set'
"##;

const WINDOWS_USER_DATA: &str = r##"<powershell>
# Console builder guard. The instance's shutdown behaviour is "terminate", so a shutdown ends
# it. A SYSTEM scheduled task (it survives reboots) runs the guard at startup and every minute.
# Every program is called by its full path: the user's builds must not be able to put one of
# theirs in the way.
$system = "$env:SystemRoot\System32"
New-Item -ItemType Directory -Force -Path 'C:\console\active', 'C:\console\tasks' | Out-Null
# What SYSTEM runs and reads lives here: only SYSTEM and Administrators may change it.
# (A failure must not stop the guard's registration below; the image bake checks this ACL.)
& "$system\icacls.exe" 'C:\console' /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX' | Out-Null
$guard = @'
# Console builder guard (task console-guard: at startup and every minute, as SYSTEM).
# 1. Lifetime: shut down at this instance's ExpiresAt tag (instance metadata), but never later
#    than @FALLBACK_MIN@ minutes after boot (the tag comes from the launching PC's clock).
# 2. Idle: shut down after @IDLE_MIN@ minutes without a running command. A running command is a
#    file in C:\console\active younger than @MAX_JOB_MIN@ minutes (older ones were left by
#    killed jobs).
# Backstop in case the guard stops running: Windows' own shutdown timer for the same deadline,
# set at every start of the guard (while one is pending, Windows refuses another, which is
# fine); a shutdown of the guard's own cancels it first.
$shutdown = "$env:SystemRoot\System32\shutdown.exe"
function Stop-Builder([string]$Reason) {
  & $shutdown /a 2>&1 | Out-Null
  & $shutdown /s /f /t 0 /c $Reason
  exit 0
}
$now = (Get-Date).ToUniversalTime()
$boot = $now.AddMilliseconds(-[double][Environment]::TickCount)
$deadline = $boot.AddMinutes(@FALLBACK_MIN@)
try {
  $token = Invoke-RestMethod -UseBasicParsing -TimeoutSec 5 -Method Put -Uri 'http://169.254.169.254/latest/api/token' -Headers @{ 'X-aws-ec2-metadata-token-ttl-seconds' = '60' }
  $expires = Invoke-RestMethod -UseBasicParsing -TimeoutSec 5 -Uri 'http://169.254.169.254/latest/meta-data/tags/instance/ExpiresAt' -Headers @{ 'X-aws-ec2-metadata-token' = "$token" }
  if ("$expires" -match '^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$') {
    $styles = [Globalization.DateTimeStyles]'AssumeUniversal, AdjustToUniversal'
    $tagged = [DateTime]::ParseExact("$expires", "yyyy-MM-dd'T'HH:mm:ss'Z'", [Globalization.CultureInfo]::InvariantCulture, $styles)
    if ($tagged -lt $deadline) { $deadline = $tagged }
  }
} catch { }
if ($now -ge $deadline) { Stop-Builder 'console builder: lifetime reached' }
$left = [int][Math]::Ceiling(($deadline - $now).TotalSeconds)
if ($left -gt 60) { & $shutdown /s /f /t $left /c 'console builder: lifetime backstop' 2>&1 | Out-Null }
$busy = @(Get-ChildItem -Path 'C:\console\active' -File -ErrorAction SilentlyContinue | Where-Object { $_.LastWriteTimeUtc -gt $now.AddMinutes(-@MAX_JOB_MIN@) })
if ($busy.Count -gt 0) { exit 0 }
$last = $boot
$marker = Get-Item -Path 'C:\console\last-activity' -ErrorAction SilentlyContinue
if ($marker -and $marker.LastWriteTimeUtc -gt $last) { $last = $marker.LastWriteTimeUtc }
if (($now - $last).TotalSeconds -ge @IDLE_SECS@) { Stop-Builder 'console builder: idle' }
'@
Set-Content -Path 'C:\console\guard.ps1' -Value $guard -Encoding ASCII
$powershell = "$system\WindowsPowerShell\v1.0\powershell.exe"
$action = New-ScheduledTaskAction -Execute $powershell -Argument '-NoProfile -NonInteractive -File C:\console\guard.ps1'
# A repetition without a duration repeats indefinitely; the startup trigger reuses it.
$every = New-ScheduledTaskTrigger -Once -At (Get-Date).AddMinutes(1) -RepetitionInterval (New-TimeSpan -Minutes 1)
$startup = New-ScheduledTaskTrigger -AtStartup
$startup.Repetition = $every.Repetition
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes 5) -MultipleInstances IgnoreNew -StartWhenAvailable
Register-ScheduledTask -TaskName 'console-guard' -Action $action -Trigger @($every, $startup) -Settings $settings -User 'SYSTEM' -RunLevel Highest -Force | Out-Null
# The first run of the guard now: it sets the backstop even if the task never starts.
& $powershell -NoProfile -NonInteractive -File 'C:\console\guard.ps1'
@DESKTOP_SETUP@</powershell>
"##;

/// The part of a GPU desktop builder's user data before the desktop setup (see "GPU builders"):
/// the NVIDIA driver, downloaded from the farm's bucket with the instance's role, checked (its
/// size, its pinned SHA-256, NVIDIA's valid Authenticode signature), and installed silently;
/// GRID's license page
/// off (AWS licenses GRID on EC2); and the basic display adapter switched off, so that the
/// NVIDIA GPU is the desktop's adapter (GPUI renders on the first DXGI adapter). The desktop
/// setup's restart then starts the driver. Once per instance (the marker `C:\console\gpu`); a
/// failure is recorded in `C:\console\desktop-failed` for the desktop probe.
const WINDOWS_GPU_SETUP: &str = r##"# GPU builder: the NVIDIA driver, before the restart of the desktop setup.
if (-not (Test-Path -LiteralPath 'C:\console\gpu')) {
  $ErrorActionPreference = 'Stop'
  try {
    New-Item -ItemType Directory -Force -Path 'C:\console\dl' | Out-Null
    $driver = 'C:\console\dl\nvidia-driver.exe'
    & 'C:\Program Files\Amazon\AWSCLIV2\aws.exe' s3 cp @DRIVER_URL@ $driver --region @REGION@ --only-show-errors
    if ($LASTEXITCODE -ne 0) { throw "downloading the driver exited with $LASTEXITCODE" }
    $size = (Get-Item -LiteralPath $driver).Length
    if ($size -ne @DRIVER_SIZE@) { throw "the driver has $size bytes, not @DRIVER_SIZE@" }
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $driver).Hash.ToLowerInvariant()
    if ($hash -ne '@DRIVER_SHA@') { throw "the driver has sha256 $hash, not the pinned @DRIVER_SHA@" }
    $signature = Get-AuthenticodeSignature -LiteralPath $driver
    $signer = "$($signature.SignerCertificate.Subject)"
    if ($signature.Status -ne 'Valid' -or $signer -notmatch '(^|, )O=NVIDIA Corporation(,|$)') { throw "the driver is not validly signed by NVIDIA: $($signature.Status), $signer" }
    $setup = Start-Process -FilePath $driver -ArgumentList @('-s', '-noreboot') -PassThru -Wait
    if (@(0, 1, 3010) -notcontains $setup.ExitCode) { throw "the driver's installer exited with $($setup.ExitCode)" }
    New-Item -Path 'HKLM:\SOFTWARE\NVIDIA Corporation\Global\GridLicensing' -Force | Out-Null
    Set-ItemProperty -Path 'HKLM:\SOFTWARE\NVIDIA Corporation\Global\GridLicensing' -Name 'NvCplDisableManageLicensePage' -Value 1 -Type DWord
    # The DCH driver's "NVIDIA Control Panel is not found" notification would sit on the desktop
    # beside the windows under test.
    New-Item -Path 'HKLM:\SYSTEM\CurrentControlSet\Services\nvlddmkm\Global\NVTweak' -Force | Out-Null
    Set-ItemProperty -Path 'HKLM:\SYSTEM\CurrentControlSet\Services\nvlddmkm\Global\NVTweak' -Name 'DisableStoreNvCplNotifications' -Value 1 -Type DWord
    Get-PnpDevice -Class Display -ErrorAction SilentlyContinue | Where-Object { $_.FriendlyName -like 'Microsoft Basic Display*' } | Disable-PnpDevice -Confirm:$false
    Remove-Item -LiteralPath $driver -Force
    Set-Content -Path 'C:\console\gpu' -Value "NVIDIA driver installed, signed by $signer"
  } catch {
    Set-Content -Path 'C:\console\desktop-failed' -Value "GPU driver: $_"
  }
}
"##;

/// The part of a desktop builder's user data after the guard (see "Desktop builders"): the
/// auto-logon of `console-runner`, then one restart. It runs once per instance (the marker
/// `C:\console\desktop`); a failure is recorded in `C:\console\desktop-failed` for the desktop
/// probe, and the builder is then not restarted.
const WINDOWS_DESKTOP_SETUP: &str = r##"# Desktop builder: console-runner is logged on to the console session at every boot, so that
# `remote run --desktop` can run commands in its desktop session.
if (-not (Test-Path -LiteralPath 'C:\console\desktop')) {
  $ErrorActionPreference = 'Stop'
  try {
    # LsaStorePrivateData through P/Invoke: the documented way to store the auto-logon password
    # as the LSA secret DefaultPassword, where Winlogon reads it. Only SYSTEM and administrators
    # can read LSA secrets.
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
public static class ConsoleAutoLogon {
  [StructLayout(LayoutKind.Sequential)]
  struct LsaText { public ushort Length; public ushort MaximumLength; public IntPtr Buffer; }
  [StructLayout(LayoutKind.Sequential)]
  struct LsaAttributes { public int Length; public IntPtr RootDirectory; public IntPtr ObjectName; public uint Attributes; public IntPtr SecurityDescriptor; public IntPtr SecurityQualityOfService; }
  [DllImport("advapi32.dll")] static extern uint LsaOpenPolicy(IntPtr system, ref LsaAttributes attributes, uint access, out IntPtr policy);
  [DllImport("advapi32.dll")] static extern uint LsaStorePrivateData(IntPtr policy, ref LsaText name, ref LsaText data);
  [DllImport("advapi32.dll")] static extern uint LsaClose(IntPtr policy);
  [DllImport("advapi32.dll")] static extern int LsaNtStatusToWinError(uint status);
  // POLICY_CREATE_SECRET: create or change a secret.
  const uint PolicyCreateSecret = 0x20;
  static LsaText Text(string value) {
    var text = new LsaText();
    text.Buffer = Marshal.StringToHGlobalUni(value);
    text.Length = (ushort)(value.Length * 2);
    text.MaximumLength = (ushort)(value.Length * 2 + 2);
    return text;
  }
  public static void StoreSecret(string name, string value) {
    var attributes = new LsaAttributes();
    IntPtr policy;
    uint status = LsaOpenPolicy(IntPtr.Zero, ref attributes, PolicyCreateSecret, out policy);
    if (status != 0) throw new Win32Exception(LsaNtStatusToWinError(status));
    var key = Text(name);
    var data = Text(value);
    try {
      status = LsaStorePrivateData(policy, ref key, ref data);
      if (status != 0) throw new Win32Exception(LsaNtStatusToWinError(status));
    } finally {
      // The copy of the secret in unmanaged memory is cleared before it is freed.
      Marshal.ZeroFreeGlobalAllocUnicode(data.Buffer);
      Marshal.FreeHGlobal(key.Buffer);
      LsaClose(policy);
    }
  }
}
'@
@NEW_PASSWORD@
    # The base image has no standard user (a fresh machine); an image made by a bake has it.
    if (-not (Get-LocalUser -Name 'console-runner' -ErrorAction SilentlyContinue)) {
      $secret = ConvertTo-SecureString -String (New-Password) -AsPlainText -Force
      New-LocalUser -Name 'console-runner' -Password $secret -PasswordNeverExpires -AccountNeverExpires -Description 'Console builds and tests (standard user)' | Out-Null
      Remove-Variable -Name secret
      Add-LocalGroupMember -Group 'Users' -Member 'console-runner'
      # The parent of the runs' directories, as the bake makes it.
      New-Item -ItemType Directory -Force -Path 'C:\r' | Out-Null
      & "$system\icacls.exe" 'C:\r' /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX' | Out-Null
    }
    # Made here, set on the account, stored only as the LSA secret; never printed, logged,
    # written to a file or a registry value, or sent anywhere.
    $password = New-Password
    Set-LocalUser -Name 'console-runner' -Password (ConvertTo-SecureString -String $password -AsPlainText -Force)
    [ConsoleAutoLogon]::StoreSecret('DefaultPassword', $password)
    Remove-Variable -Name password
    $winlogon = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
    Remove-ItemProperty -Path $winlogon -Name 'DefaultPassword' -ErrorAction SilentlyContinue
    Set-ItemProperty -Path $winlogon -Name 'DefaultUserName' -Value 'console-runner'
    Set-ItemProperty -Path $winlogon -Name 'DefaultDomainName' -Value $env:COMPUTERNAME
    Set-ItemProperty -Path $winlogon -Name 'AutoAdminLogon' -Value '1'
    # After a logoff Winlogon logs the user on again at once: jobs log the user off before and
    # after each run, so that no process of one run survives into the next.
    Set-ItemProperty -Path $winlogon -Name 'ForceAutoLogon' -Value '1'
    Set-Content -Path 'C:\console\desktop' -Value 'auto-logon of console-runner set up'
    # Windows refuses a restart while the guard's backstop shutdown is pending; it is cancelled
    # (the guard sets it again after the restart).
    & { $ErrorActionPreference = 'Continue'; & "$system\shutdown.exe" /a 2>&1 | Out-Null }
    & "$system\shutdown.exe" /r /t 5 /c 'console builder: restart for the desktop logon'
  } catch {
    Set-Content -Path 'C:\console\desktop-failed' -Value "$_"
  }
}
"##;

/// PowerShell: a new random password for `console-runner`.
const PS_NEW_PASSWORD: &str = r##"function New-Password {
  # 24 bytes from the system's cryptographic random generator in Base64, plus one character of
  # each class the password policy asks for. Made on the builder; never printed, logged,
  # written to a file, or sent anywhere.
  $bytes = New-Object byte[] 24
  $rng = New-Object System.Security.Cryptography.RNGCryptoServiceProvider
  $rng.GetBytes($bytes)
  $rng.Dispose()
  return [Convert]::ToBase64String($bytes) + 'aA1!'
}"##;

/// PowerShell, SYSTEM: ends the processes of `console-runner` between runs. Hygiene, not a
/// security boundary: SYSTEM never works on anything the user can write.
const PS_STOP_RUNNER: &str = r##"function Stop-Runner([int]$KeepSession = -1, [datetime]$Since = [datetime]::MaxValue) {
  # Best effort, round after round for at most 30 rounds: the user's own scheduled tasks are
  # removed and its processes killed, until a round finds no process and no task is registered
  # after it (a process killed in a round may have registered a task after the round removed
  # them). Returns what is left, as text. A desktop builder keeps the session Winlogon opened
  # after the logoff ($KeepSession, processes started after $Since; see Reset-Desktop).
  $ErrorActionPreference = 'Continue'
  $sid = (Get-LocalUser -Name 'console-runner').SID.Value
  $left = @()
  $tasks = @()
  for ($round = 0; $round -lt 30; $round++) {
    foreach ($task in @(Get-ScheduledTask -ErrorAction SilentlyContinue | Where-Object { ($_.Principal.UserId -match '(^|\\)console-runner$') -or ($_.Principal.UserId -eq $sid) })) {
      Unregister-ScheduledTask -TaskName $task.TaskName -TaskPath $task.TaskPath -Confirm:$false -ErrorAction SilentlyContinue
    }
    $left = @(Get-Process -IncludeUserName -ErrorAction SilentlyContinue | Where-Object { $_.UserName -like '*\console-runner' -and -not ($_.SessionId -eq $KeepSession -and $_.StartTime -ge $Since) })
    foreach ($process in $left) { try { $process.Kill() } catch { } }
    $tasks = @(Get-ScheduledTask -ErrorAction SilentlyContinue | Where-Object { ($_.Principal.UserId -match '(^|\\)console-runner$') -or ($_.Principal.UserId -eq $sid) })
    if ($left.Count -eq 0 -and $tasks.Count -eq 0) { return }
    Start-Sleep -Milliseconds 500
  }
  $found = @($left | ForEach-Object { 'process {0} ({1})' -f $_.ProcessName, $_.Id }) + @($tasks | ForEach-Object { 'task ' + $_.TaskPath + $_.TaskName })
  return $found
}"##;

/// Bash, root: ends the processes of `runner`. Hygiene, not a security boundary: root never
/// works on anything the user can write.
const SH_STOP_RUNNER: &str = r##"# Best effort, round after round for at most 30 rounds: runner's processes are killed, then
# its crontab is removed (so that no killed process added one after the removal), until no
# process is left. Fails (status 1) if some are left.
stop_runner() {
  local round
  for round in $(seq 30); do
    pkill -KILL -u runner > /dev/null 2>&1 || true
    crontab -r -u runner > /dev/null 2>&1 || true
    if ! pgrep -u runner > /dev/null 2>&1; then return 0; fi
    sleep 0.5
  done
  echo "note: processes of runner still run: $(pgrep -l -u runner | tr '\n' ' ')"
  return 1
}"##;

/// PowerShell, SYSTEM (needs `$system`): the two files of a run that SYSTEM reads.
const PS_RUN_FILE: &str = r##"function Open-RunFile([string]$Path) {
  # SYSTEM reads only files it made itself, through a handle opened before the runner can touch
  # them and kept open: console-runner may read, write, and append them (R,W), but not delete,
  # rename, re-permission, or own them, and while the handle is open (no delete sharing) nobody
  # can delete or rename them. Every read goes to this file, whatever happens to its name.
  New-Item -ItemType File -Path $Path | Out-Null
  & "$system\icacls.exe" $Path /inheritance:r /grant:r '*S-1-5-18:F' '*S-1-5-32-544:F' 'console-runner:(R,W)' | Out-Null
  if ($LASTEXITCODE -ne 0) { throw "icacls $Path exited with $LASTEXITCODE" }
  return New-Object System.IO.FileStream($Path, 'Open', 'Read', 'ReadWrite', 1)
}
function Read-RunFile([System.IO.FileStream]$Stream, [long]$From) {
  # The bytes from $From to the file's current end.
  $length = $Stream.Length
  if ($length -le $From) { return ,(New-Object byte[] 0) }
  $buffer = New-Object byte[] ($length - $From)
  $null = $Stream.Seek($From, 'Begin')
  $read = [Math]::Max(0, $Stream.Read($buffer, 0, $buffer.Length))
  if ($read -lt $buffer.Length) { [Array]::Resize([ref]$buffer, $read) }
  return ,$buffer
}"##;

/// PowerShell, SYSTEM: the desktop session of `console-runner`.
const PS_DESKTOP_SESSION: &str = r##"function Find-DesktopSession([datetime]$Since = [datetime]::MinValue) {
  # console-runner's shell (explorer.exe) in an interactive session, started at $Since or later:
  # the auto-logon has happened and the desktop is up. Returns the session ID, or nothing.
  $shell = @(Get-Process -Name 'explorer' -IncludeUserName -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -gt 0 -and $_.UserName -like '*\console-runner' -and $_.StartTime -ge $Since })
  if ($shell.Count -gt 0) { return $shell[0].SessionId }
}"##;

/// The desktop probe (see [`desktop_probe`]).
const WINDOWS_DESKTOP_PROBE: &str = r##"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
@DESKTOP_SESSION@
if (Test-Path -LiteralPath 'C:\console\desktop-failed') {
  Write-Output ('desktop: the auto-logon setup failed: ' + (Get-Content -LiteralPath 'C:\console\desktop-failed' -Raw))
  exit 2
}
$deadline = (Get-Date).AddSeconds(@WAIT_SECS@)
while ($true) {
  $session = Find-DesktopSession
  if ($session) { Write-Output "desktop: console-runner is logged on in session $session"; exit 0 }
  if ((Get-Date) -gt $deadline) { break }
  Start-Sleep -Seconds 5
}
$up = [int]([Environment]::TickCount / 1000)
Write-Output ("desktop: console-runner is not logged on yet (up {0} s, auto-logon set up: {1})" -f $up, (Test-Path -LiteralPath 'C:\console\desktop'))
exit 1
"##;

const LINUX_JOB: &str = r##"set -uo pipefail
# One output stream: SSM logs stdout and stderr separately, which would reorder lines.
exec 2>&1
export HOME=/root
# Root's part uses system tools only; /opt/cargo/bin is only in build_env.
export PATH=@ROOT_PATH@
run=@RUN@
bucket=@BUCKET@
# The run's own directory, new for the run (a Linux builder serves one run); root makes it,
# gives it to the user while it is empty, and never deletes or walks it.
runs=@RUNS@
work="$runs/$run"
# Root's own files: the bundle, the log, the status, the cache statistics.
out="/var/console/out-$run"
# The user's command runs as `runner` (no sudo rights) unless --as-system: an empty prefix.
as_user=(@AS_USER@)
build_env=(env RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:@ROOT_PATH@
  CARGO_TERM_COLOR=never CARGO_INCREMENTAL=0 RUSTC_WRAPPER=/opt/cargo/bin/sccache
  SCCACHE_BUCKET=@BUCKET@ SCCACHE_REGION=@REGION@ SCCACHE_S3_KEY_PREFIX=@CACHE_PREFIX@
  SCCACHE_S3_USE_SSL=true SCCACHE_SERVER_PORT=@SCCACHE_PORT@
  CONSOLE_DEV_CACHE=@DEV_CACHE@ @DETACHMENT@)
# The user's arguments, one single-quoted word each; they are never parsed by a shell again.
cargo_args=(@CARGO_ARGS@)
prepare_args=(@PREPARE_ARGS@)
# What the command runs in: nothing, or a desktop session (--desktop) that then runs it.
session=()
# A desktop run's screenshots (runner's directory), and whether runner has a user manager.
shots=
user_manager=
# Build results are collected and uploaded by the user that made them, so root never reads a
# file the build could have replaced with a link. A fixed text: $1 is the work directory, $2
# the destination, $3 a desktop run's screenshot directory (or empty).
collect='cd "$1" 2>/dev/null || exit 0
stage=$(mktemp -d) || exit 1
if [ -d target/nextest ]; then
  (cd target && find nextest -type f -name junit.xml -exec cp --parents {} "$stage/" \;)
fi
if [ -d target/criterion ]; then
  (cd target && find criterion -type f -name "*.json" -exec cp --parents {} "$stage/" \;)
fi
if [ -n "${3:-}" ] && [ -d "$3" ]; then cp -R -P "$3" "$stage/screenshots"; fi
aws s3 cp "$stage" "$2" --recursive --no-follow-symlinks --only-show-errors
status=$?
rm -rf "$stage"
exit $status'
# The checkout's nextest configuration asks for JUnit, added by the user to its own checkout.
junit='cd "$1" || exit 1
if ! grep -qs junit .config/nextest.toml; then
  mkdir -p .config
  printf "\n[profile.default.junit]\npath = \"junit.xml\"\n\n[profile.ci.junit]\npath = \"junit.xml\"\n" >> .config/nextest.toml
fi'
@STOP_RUNNER@
code=1
mkdir -p /var/console/active "$out"
touch "/var/console/active/$run" /var/console/last-activity
finish() {
  local status=$?
  # AWS's notice that it reclaims this spot builder (IMDSv2 spot/instance-action): the shutdown
  # ends the build, and the run's client retries on a new builder.
  if [ "$code" != 0 ]; then
    local token action
    token=$(curl -sf -m 5 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' \
      http://169.254.169.254/latest/api/token) || token=
    action=$(curl -sf -m 5 -H "X-aws-ec2-metadata-token: $token" \
      http://169.254.169.254/latest/meta-data/spot/instance-action) || action=
    if [ -n "$action" ]; then echo "@BUILDER_LOST@ spot interruption $action"; fi
  fi
  echo "$code" > "$out/exit-code"
  "${as_user[@]}" "${build_env[@]}" /opt/cargo/bin/sccache --show-stats > "$out/sccache.txt" 2>&1
  "${as_user[@]}" "${build_env[@]}" bash -c "$collect" collect "$work" "s3://$bucket/results/$run/" "$shots" \
    || echo "warning: uploading the build results failed"
  # Root's own files only.
  aws s3 cp "$out" "s3://$bucket/results/$run/" --recursive --no-follow-symlinks --only-show-errors \
    || echo "warning: uploading the results failed"
  cd /
  # runner's user manager goes with the run (it would otherwise start runner's units again).
  if [ -n "$user_manager" ]; then
    loginctl disable-linger runner > /dev/null 2>&1
    loginctl terminate-user runner > /dev/null 2>&1
  fi
  # Hygiene: no process of the run outlives it (as far as stop_runner gets).
  stop_runner || true
  rm -rf "$out" "/var/console/active/$run"
  touch /var/console/last-activity
  # SSM reboots the instance when a script exits with 194; the true status is in exit-code.
  if [ "$status" -eq 194 ]; then echo "note: exit status 194 is reported to SSM as 1"; exit 1; fi
}
trap finish EXIT
echo "== identity"
"${as_user[@]}" id
echo "== fetch $run"
install -d -m 0755 "$runs" || exit
mkdir -m 0700 "$work" || exit
if [ "${#as_user[@]}" -gt 0 ]; then chown runner:runner "$work" || exit; fi
aws s3 cp "s3://$bucket/bundles/$run.bundle" "$out/src.bundle" --only-show-errors || exit
chmod 0644 "$out/src.bundle"
"${as_user[@]}" git init -q "$work" || exit
"${as_user[@]}" git -C "$work" fetch -q "$out/src.bundle" HEAD || exit
"${as_user[@]}" git -C "$work" -c advice.detachedHead=false checkout -q --detach FETCH_HEAD || exit
rm -f "$out/src.bundle"
echo "== commit $("${as_user[@]}" git -C "$work" rev-parse --short HEAD)"
"${as_user[@]}" bash -c "$junit" junit "$work" || exit
@SCRATCH_VOLUME@
@USER_MANAGER@
@DESKTOP@
cd "$work" || exit
# The command timeout bounds both commands together; SSM's own limit is a few minutes longer,
# so finish always runs.
deadline=$(( $(date +%s) + @TIMEOUT_SECS@ ))
left() { local s=$(( deadline - $(date +%s) )); if [ "$s" -lt 1 ]; then s=1; fi; echo "$s"; }
if [ "${#prepare_args[@]}" -gt 0 ]; then
  echo "== cargo ${prepare_args[*]}"
  "${as_user[@]}" "${build_env[@]}" timeout -k 60 "$(left)" /opt/cargo/bin/cargo "${prepare_args[@]}" 2>&1 \
    | tee "$out/prepare.log"
  code=${PIPESTATUS[0]}
  if [ "$code" -ne 0 ]; then echo "== cargo exited with $code"; exit "$code"; fi
fi
echo "== @PROGRAM_NAME@ ${cargo_args[*]}"
started=$(date +%s)
"${as_user[@]}" "${build_env[@]}" timeout -k 60 "$(left)" "${session[@]}" @PROGRAM@ "${cargo_args[@]}" 2>&1 \
  | tee "$out/cargo.log"
code=${PIPESTATUS[0]}
echo "== @PROGRAM_NAME@ exited with $code after $(( $(date +%s) - started )) s"
exit "$code"
"##;

/// Bash, root's part of a Linux job with `--scratch-volume` (see "Scratch volume" in the module
/// documentation): finds the empty volume, formats and mounts it, makes the run's directory on
/// it, and names that directory in the command's environment.
const SH_SCRATCH_VOLUME: &str = r##"# The scratch volume: the empty gp3 volume attached at launch, the one whole disk of exactly
# @SCRATCH_GIB@ GiB without a partition or a file system. Its inode tables are written now, so no
# background initialisation runs while the command measures. The run's directory on it is given
# to the user while it is empty, like the run's directory; the volume ends with the builder.
echo "== scratch volume"
scratch_dev=
for disk in $(lsblk -dnpo NAME,TYPE | awk '$2 == "disk" { print $1 }'); do
  if [ "$(lsblk -dnbo SIZE "$disk" | tr -d ' ')" = @SCRATCH_BYTES@ ] \
    && [ "$(lsblk -nro NAME "$disk" | wc -l)" = 1 ] && ! blkid -p "$disk" > /dev/null 2>&1; then
    if [ -n "$scratch_dev" ]; then echo "error: more than one empty disk of @SCRATCH_GIB@ GiB"; exit 1; fi
    scratch_dev=$disk
  fi
done
if [ -z "$scratch_dev" ]; then echo "error: no empty disk of @SCRATCH_GIB@ GiB"; exit 1; fi
mkfs.ext4 -q -F -L console-scratch -E lazy_itable_init=0,lazy_journal_init=0,nodiscard "$scratch_dev" || exit
install -d -m 0755 @SCRATCH_MOUNT@ || exit
mount -o noatime "$scratch_dev" @SCRATCH_MOUNT@ || exit
scratch=@SCRATCH_DIR@
mkdir -m 0700 "$scratch" || exit
if [ "${#as_user[@]}" -gt 0 ]; then chown runner:runner "$scratch" || exit; fi
build_env+=("@SCRATCH_VAR@=$scratch")
echo "== scratch volume: $scratch_dev, @SCRATCH_GIB@ GiB, ext4; the run's directory $scratch""##;

/// Bash, root's part of a Linux job with `--user-manager` (see "Desktop builders"): `runner` may
/// linger, so logind starts its systemd user manager with its runtime directory and session bus,
/// which the command gets; the job ends both when the run ends.
const SH_USER_MANAGER: &str = r##"# runner's systemd user manager for this run (--user-manager), for the command's user units.
echo "== user manager of runner (loginctl enable-linger runner)"
loginctl enable-linger runner || exit
user_manager=$(id -u runner) || exit
for _ in $(seq 60); do
  if systemctl is-active --quiet "user@$user_manager.service" && [ -S "/run/user/$user_manager/bus" ]; then break; fi
  sleep 1
done
systemctl is-active --quiet "user@$user_manager.service" || { echo "error: runner's user manager did not start"; exit 1; }
[ -S "/run/user/$user_manager/bus" ] || { echo "error: runner's user manager has no session bus"; exit 1; }
build_env+=("XDG_RUNTIME_DIR=/run/user/$user_manager" "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$user_manager/bus")
echo "== user manager: user@$user_manager.service, runtime directory /run/user/$user_manager""##;

/// Bash, root's part of a Linux job with `--desktop` (see "Desktop builders"): a new directory of
/// `runner`'s for the screenshots (made empty, like the run's directory), and the session the
/// command runs in: [`SH_DESKTOP_SESSION`] as `runner`, in a D-Bus session of its own
/// (`dbus-run-session`), or in the user manager's with `--user-manager`.
const SH_DESKTOP: &str = r##"# The command's desktop (--desktop, @MODE@), made by the session below as runner.
echo "== desktop: @MODE@"
shots="$runs/$run.screenshots"
mkdir -m 0700 "$shots" || exit
chown runner:runner "$shots" || exit
desktop=$(cat <<'CONSOLE_DESKTOP_EOF'
@DESKTOP_SESSION@
CONSOLE_DESKTOP_EOF
)
if [ -n "$user_manager" ]; then
  session=(bash -c "$desktop" desktop "$shots" @MODE@)
else
  session=(dbus-run-session -- bash -c "$desktop" desktop "$shots" @MODE@)
fi"##;

/// Bash, as `runner`, the session of a Linux desktop run (`bash -c` with the screenshot
/// directory, the mode `x11` or `sway`, then the command): starts the display (Xvfb, or a headless
/// sway with the pixman renderer and no Xwayland) with Mesa's software Vulkan (lavapipe) for
/// GPUI's renderer, switches the AT-SPI bus on in the D-Bus session it runs in, saves a screenshot
/// every few seconds when the screen changed (ImageMagick's `import`, or `grim`), runs the
/// command, and returns its status. The command finds the desktop's kind and the screenshot
/// directory in its environment.
const SH_DESKTOP_SESSION: &str = r##"set -u
shots=$1
mode=$2
shift 2
export @DESKTOP_VAR@="$mode" @SCREENSHOTS_VAR@="$shots"
if [ -z "${XDG_RUNTIME_DIR:-}" ]; then
  XDG_RUNTIME_DIR=$(mktemp -d) || exit 1
  export XDG_RUNTIME_DIR
fi
log="$XDG_RUNTIME_DIR/display.log"
# GPUI renders through Vulkan; with no GPU, through Mesa's software rasterizer lavapipe.
lavapipe=$(ls /usr/share/vulkan/icd.d/lvp_icd*.json 2> /dev/null | head -n 1)
if [ -n "$lavapipe" ]; then export VK_ICD_FILENAMES="$lavapipe"; fi
device=$(vulkaninfo --summary 2> /dev/null | grep -m 1 deviceName | sed 's/.*= *//')
if [ "$mode" = sway ]; then
  unset DISPLAY
  export WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1
  printf 'xwayland disable\noutput HEADLESS-1 resolution @SCREEN@\n' > "$XDG_RUNTIME_DIR/sway.config"
  sway --config "$XDG_RUNTIME_DIR/sway.config" > "$log" 2>&1 &
  display=$!
  ready() {
    local socket
    socket=$(ls "$XDG_RUNTIME_DIR" 2> /dev/null | grep -E '^wayland-[0-9]+$' | head -n 1)
    [ -n "$socket" ] || return 1
    export WAYLAND_DISPLAY="$socket"
    SWAYSOCK=$(ls "$XDG_RUNTIME_DIR"/sway-ipc.*.sock 2> /dev/null | head -n 1)
    [ -n "$SWAYSOCK" ] || return 1
    export SWAYSOCK
    swaymsg -t get_outputs > /dev/null 2>&1
  }
  shoot() { grim "$1"; }
else
  unset WAYLAND_DISPLAY
  Xvfb @X_DISPLAY@ -screen 0 @SCREEN@x24 -nolisten tcp -noreset > "$log" 2>&1 &
  display=$!
  export DISPLAY=@X_DISPLAY@
  ready() { xdotool getdisplaygeometry > /dev/null 2>&1; }
  shoot() { import -window root "png:$1"; }
fi
for _ in $(seq 60); do
  if ready; then break; fi
  sleep 0.5
done
if ! ready; then
  echo "desktop: the $mode display did not start:"
  cat "$log"
  kill "$display" 2> /dev/null
  exit 1
fi
# AT-SPI for the window's accessibility tree (the drivers read it, as Orca does).
if dbus-send --session --print-reply --dest=org.a11y.Bus /org/a11y/bus \
  org.freedesktop.DBus.Properties.Set string:org.a11y.Status string:IsEnabled variant:boolean:true > /dev/null 2>&1; then
  atspi=on
else
  atspi="off (the AT-SPI bus could not be switched on)"
fi
(
  count=0
  last=
  start=$(date +%s)
  while [ "$count" -lt @SHOT_MAX@ ]; do
    if shoot "$shots/.next.png" 2>> "$shots/.errors"; then
      sum=$(sha256sum "$shots/.next.png" | cut -d ' ' -f 1)
      if [ "$sum" != "$last" ]; then
        count=$((count + 1))
        last=$sum
        mv "$shots/.next.png" "$(printf '%s/%03d-%05ds.png' "$shots" "$count" "$(( $(date +%s) - start ))")"
      fi
    fi
    sleep @SHOT_EVERY@
  done
) &
shooter=$!
echo "== desktop: $mode on ${WAYLAND_DISPLAY:-${DISPLAY:-}}, Vulkan ${device:-no device} (${lavapipe:-no lavapipe}), AT-SPI $atspi, a screenshot every @SHOT_EVERY@ s"
"$@"
status=$?
kill "$shooter" "$display" 2> /dev/null
wait 2> /dev/null
rm -f "$shots/.next.png"
if [ -s "$shots/.errors" ]; then mv "$shots/.errors" "$shots/error.txt"; else rm -f "$shots/.errors"; fi
exit "$status""##;

/// PowerShell, the SYSTEM part of a Windows job with `--scratch-volume` (see "Scratch volume" in
/// the module documentation): finds the empty volume, formats it, gives it its drive, and makes
/// the run's directory on it, given to the user while it is empty like the run's directory.
const PS_SCRATCH_VOLUME: &str = r##"  # The scratch volume: the empty gp3 volume attached at launch, the one disk of exactly
  # @SCRATCH_GIB@ GiB that is neither the boot nor the system disk. The builder is the run's own,
  # so nothing was ever written to it; EC2Launch may have initialized it at boot, so a disk that is
  # not raw is cleared first. The volume ends with the builder.
  Write-Output '== scratch volume'
  $scratchDisks = @(Get-Disk | Where-Object { -not $_.IsBoot -and -not $_.IsSystem -and $_.Size -eq @SCRATCH_BYTES@ })
  if ($scratchDisks.Count -ne 1) { throw "expected one data disk of @SCRATCH_GIB@ GiB, found $($scratchDisks.Count)" }
  $scratchDisk = $scratchDisks[0].Number
  if ($scratchDisks[0].IsOffline) { Set-Disk -Number $scratchDisk -IsOffline $false }
  if ($scratchDisks[0].IsReadOnly) { Set-Disk -Number $scratchDisk -IsReadOnly $false }
  if ($scratchDisks[0].PartitionStyle -ne 'RAW') { Clear-Disk -Number $scratchDisk -RemoveData -RemoveOEM -Confirm:$false }
  Initialize-Disk -Number $scratchDisk -PartitionStyle GPT
  $scratchPartition = New-Partition -DiskNumber $scratchDisk -UseMaximumSize -DriveLetter @SCRATCH_DRIVE@
  $null = Format-Volume -Partition $scratchPartition -FileSystem NTFS -NewFileSystemLabel 'console-scratch' -Confirm:$false
  $scratchDir = @SCRATCH_DIR@
  New-Item -ItemType Directory -Path $scratchDir | Out-Null
  if (-not $asSystem) {
    & "$system\icacls.exe" $scratchDir /setowner 'console-runner' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls /setowner $scratchDir exited with $LASTEXITCODE" }
    & "$system\icacls.exe" $scratchDir /grant 'console-runner:(OI)(CI)M' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls /grant $scratchDir exited with $LASTEXITCODE" }
  }
  Write-Output "== scratch volume: disk $scratchDisk, @SCRATCH_GIB@ GiB, NTFS; the run's directory $scratchDir""##;

/// The SYSTEM part of a Windows job: markers, hygiene (no process of the user from an earlier
/// run; a fresh desktop session), the run's two files that SYSTEM reads (in a directory of
/// SYSTEM's), the run's new directory given to the user, the environment of the run, the user's
/// scheduled task (a password task, or on a desktop builder an interactive one; a child process
/// with `--as-system`), the log stream, and the end: the task is unregistered (and with it a
/// stored password), SYSTEM's two files deleted, and a builder whose disk is nearly full is
/// reported. SYSTEM never deletes, re-permissions, or walks anything the user could write. It
/// calls programs by full path only, gives `console-runner` Modify on the run's new directory
/// only, and reads only `job.log` and `exit-code`, through the handles of [`PS_RUN_FILE`].
const WINDOWS_JOB: &str = r##"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false } catch { }
$system = "$env:SystemRoot\System32"
$env:Path = "$system;$env:SystemRoot;$system\WindowsPowerShell\v1.0"
$powershell = "$system\WindowsPowerShell\v1.0\powershell.exe"
$run = @RUN@
$runDir = @RUN_DIR@
$files = @RUN_FILES@
$asSystem = @AS_SYSTEM@
$desktop = @DESKTOP@
$timeoutMinutes = @TIMEOUT_MIN@
$minFreeGiB = @MIN_FREE_GIB@
$taskScript = 'C:\console\tasks\task.ps1'
$taskName = 'console-run'
$environmentFile = 'C:\console\tasks\environment.json'
# The name of a third run file whose content SYSTEM keeps after the run (C:\console\kept\<run>)
# for the client to read through SSM's own report of a later command (a trial build's list of
# hashes); empty for other runs.
$keep = @KEEP@
$keepFile = $null
$body = @'
@BODY@
'@
@STOP_RUNNER@
@RUN_FILE@
@DESKTOP_SESSION@
@NEW_PASSWORD@
$position = 0
function Show-Log([bool]$All) {
  $bytes = Read-RunFile $logFile $script:position
  if ($bytes.Length -eq 0) { return }
  $end = $bytes.Length
  if (-not $All) { $end = [Array]::LastIndexOf($bytes, [byte]10) + 1 }
  if ($end -gt 0) {
    Write-Output ([System.Text.Encoding]::UTF8.GetString($bytes, 0, $end).TrimEnd("`r", "`n"))
    $script:position += $end
  }
}
function Wait-Started {
  # Until the task runs or has already written its exit code, for at most a minute.
  $deadline = (Get-Date).AddSeconds(60)
  while (-not (& $running) -and $exitFile.Length -eq 0 -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 500 }
}
function Get-SpotInterruption {
  # AWS's notice that it reclaims this spot builder (IMDSv2 spot/instance-action), or nothing.
  try {
    $token = Invoke-RestMethod -UseBasicParsing -TimeoutSec 5 -Method Put -Uri 'http://169.254.169.254/latest/api/token' -Headers @{ 'X-aws-ec2-metadata-token-ttl-seconds' = '60' }
    $action = Invoke-RestMethod -UseBasicParsing -TimeoutSec 5 -Uri 'http://169.254.169.254/latest/meta-data/spot/instance-action' -Headers @{ 'X-aws-ec2-metadata-token' = "$token" }
    return ($action | ConvertTo-Json -Compress)
  } catch {
    return $null
  }
}
function Reset-Desktop {
  # Logs console-runner off, which ends every process of its sessions; with ForceAutoLogon,
  # Winlogon logs it on again at once into a fresh session. Returns that session and the time
  # of the logoff, for Stop-Runner.
  $ErrorActionPreference = 'Continue'
  $since = Get-Date
  $sessions = @(Get-Process -IncludeUserName -ErrorAction SilentlyContinue | Where-Object { $_.UserName -like '*\console-runner' -and $_.SessionId -gt 0 } | ForEach-Object { $_.SessionId } | Sort-Object -Unique)
  foreach ($id in $sessions) { & "$system\logoff.exe" $id 2>&1 | Out-Null }
  $deadline = (Get-Date).AddMinutes(3)
  while ((Get-Date) -lt $deadline) {
    $old = @(Get-Process -IncludeUserName -ErrorAction SilentlyContinue | Where-Object { $_.UserName -like '*\console-runner' -and $_.SessionId -gt 0 -and $_.StartTime -lt $since })
    $session = Find-DesktopSession $since
    if ($old.Count -eq 0 -and $session) { return @($session, $since) }
    Start-Sleep -Seconds 2
  }
  throw 'console-runner was not logged on again after the logoff'
}
function Clear-Runner {
  # Hygiene between runs: a desktop builder's user is logged off (Winlogon logs it on again
  # into a fresh session, which is kept), and no process of an earlier run is left, as far as
  # Stop-Runner gets.
  if ($desktop) {
    $fresh = Reset-Desktop
    $left = @(Stop-Runner $fresh[0] $fresh[1])
  } else {
    $left = @(Stop-Runner)
  }
  if ($left.Count -gt 0) { Write-Output ('note: console-runner still has: ' + ($left -join ', ')) }
}
function Write-RunEnvironment {
  # The run's environment, made by SYSTEM: the machine's variables, the system folders, and
  # console-runner's profile from the profile list, with PowerShell's own modules only. Nothing
  # comes from the user's variables or registry; the task's script replaces its whole
  # environment with this one.
  $sid = (Get-LocalUser -Name 'console-runner').SID.Value
  $runnerProfile = $null
  try { $runnerProfile = (Get-ItemProperty -LiteralPath "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\$sid" -ErrorAction Stop).ProfileImagePath } catch { }
  if (-not $runnerProfile) { $runnerProfile = "$env:SystemDrive\Users\console-runner" }
  $runnerProfile = [Environment]::ExpandEnvironmentVariables($runnerProfile)
  $values = [ordered]@{}
  $machine = [Environment]::GetEnvironmentVariables('Machine')
  foreach ($name in $machine.Keys) { $values[$name] = [Environment]::ExpandEnvironmentVariables([string]$machine[$name]) }
  foreach ($name in 'SystemRoot', 'SystemDrive', 'ProgramData', 'ALLUSERSPROFILE', 'PUBLIC', 'ProgramFiles', 'ProgramFiles(x86)', 'ProgramW6432', 'CommonProgramFiles', 'CommonProgramFiles(x86)', 'CommonProgramW6432', 'COMPUTERNAME') {
    $value = [Environment]::GetEnvironmentVariable($name, 'Process')
    if ($value) { $values[$name] = $value }
  }
  $values['PSModulePath'] = "$PSHOME\Modules"
  $values['USERNAME'] = 'console-runner'
  $values['USERDOMAIN'] = $env:COMPUTERNAME
  $values['USERPROFILE'] = $runnerProfile
  $values['HOMEDRIVE'] = $runnerProfile.Substring(0, 2)
  $values['HOMEPATH'] = $runnerProfile.Substring(2)
  $values['APPDATA'] = "$runnerProfile\AppData\Roaming"
  $values['LOCALAPPDATA'] = "$runnerProfile\AppData\Local"
  $values['TEMP'] = "$runnerProfile\AppData\Local\Temp"
  $values['TMP'] = "$runnerProfile\AppData\Local\Temp"
  $values | ConvertTo-Json | Set-Content -LiteralPath $environmentFile -Encoding UTF8
}
New-Item -ItemType Directory -Force -Path 'C:\console\active', 'C:\console\tasks', 'C:\console\runs' | Out-Null
New-Item -ItemType File -Force -Path "C:\console\active\$run" | Out-Null
[System.IO.File]::WriteAllText('C:\console\last-activity', $run)
$code = 1
$process = $null
$logFile = $null
$exitFile = $null
try {
  Clear-Runner
  # The two files SYSTEM reads, made and opened by SYSTEM in a directory only SYSTEM can change,
  # before the user has access to anything of the run.
  New-Item -ItemType Directory -Path $files | Out-Null
  $logFile = Open-RunFile (Join-Path $files 'job.log')
  $exitFile = Open-RunFile (Join-Path $files 'exit-code')
  if ($keep) { $keepFile = Open-RunFile (Join-Path $files $keep) }
  # The run's own directory: new for every run, under C:\r (SYSTEM's). SYSTEM never deletes,
  # re-permissions, or walks it once the user has had access; the user's next run deletes it.
  New-Item -ItemType Directory -Path $runDir | Out-Null
@SCRATCH_VOLUME@
  Set-Content -Path $taskScript -Value $body -Encoding UTF8
  # Git reads this empty file as its global configuration, not one in the user's profile.
  [System.IO.File]::WriteAllText('C:\console\tasks\empty.gitconfig', '')
  if ($asSystem) {
    Write-Output '== running as SYSTEM (--as-system)'
    $process = Start-Process -FilePath $powershell -ArgumentList @('-NoProfile', '-NonInteractive', '-File', $taskScript) -WindowStyle Hidden -PassThru
    $null = $process.Handle
    $running = { -not $process.HasExited }
  } else {
    Write-RunEnvironment
    # The new, empty directory becomes the user's (git refuses a repository the user does not
    # own); nothing else of the builder does.
    & "$system\icacls.exe" $runDir /setowner 'console-runner' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls /setowner $runDir exited with $LASTEXITCODE" }
    & "$system\icacls.exe" $runDir /grant 'console-runner:(OI)(CI)M' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls /grant $runDir exited with $LASTEXITCODE" }
    $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes $timeoutMinutes) -MultipleInstances IgnoreNew
    $running = { (Get-ScheduledTask -TaskName $taskName).State -eq 'Running' }
    if ($desktop) {
      $session = Find-DesktopSession
      if (-not $session) { throw 'console-runner is not logged on to the desktop of this builder' }
      Write-Output "== running as console-runner in its desktop session $session (interactive task, run level Limited)"
      # An interactive task runs in the logged-on user's session, with that session's token,
      # and stores no password. Its window is hidden; the windows it opens are not.
      $action = New-ScheduledTaskAction -Execute $powershell -Argument "-NoProfile -NonInteractive -WindowStyle Hidden -File $taskScript"
      $principal = New-ScheduledTaskPrincipal -UserId 'console-runner' -LogonType Interactive -RunLevel Limited
      Register-ScheduledTask -TaskName $taskName -Action $action -Settings $settings -Principal $principal -Force | Out-Null
      Start-ScheduledTask -TaskName $taskName
      Wait-Started
    } else {
      Write-Output '== running as console-runner (standard user, scheduled task, run level Limited)'
      $action = New-ScheduledTaskAction -Execute $powershell -Argument "-NoProfile -NonInteractive -File $taskScript"
      $password = New-Password
      Set-LocalUser -Name 'console-runner' -Password (ConvertTo-SecureString -String $password -AsPlainText -Force)
      Register-ScheduledTask -TaskName $taskName -Action $action -Settings $settings -User 'console-runner' -Password $password -RunLevel Limited -Force | Out-Null
      Remove-Variable -Name password
      Start-ScheduledTask -TaskName $taskName
      Wait-Started
    }
  }
  $started = Get-Date
  while ($true) {
    $finished = ($exitFile.Length -gt 0) -and -not (& $running)
    Show-Log $false
    if ($finished) { break }
    if (-not (& $running) -and ((Get-Date) - $started).TotalSeconds -gt 60) {
      Show-Log $true
      if ($exitFile.Length -eq 0) {
        if ($asSystem) { $result = $process.ExitCode } else { $result = (Get-ScheduledTaskInfo -TaskName $taskName).LastTaskResult }
        Write-Output ("error: the job stopped without an exit code (result 0x{0:X8})" -f $result)
        $interruption = Get-SpotInterruption
        if ($interruption) { Write-Output "@BUILDER_LOST@ spot interruption $interruption" }
        break
      }
    }
    Start-Sleep -Seconds 2
  }
  Show-Log $true
  $text = [System.Text.Encoding]::ASCII.GetString((Read-RunFile $exitFile 0)).Trim()
  if ($text -match '^-?\d{1,10}$') { $code = [int]$text } elseif ($text) { Write-Output 'error: exit-code does not hold a number' }
  if ($keepFile) {
    # Read through SYSTEM's handle, kept where only SYSTEM and Administrators may write.
    $kept = Read-RunFile $keepFile 0
    New-Item -ItemType Directory -Force -Path 'C:\console\kept' | Out-Null
    [System.IO.File]::WriteAllBytes("C:\console\kept\$run", $kept)
    Write-Output ('== kept {0}: {1} bytes' -f $keep, $kept.Length)
  }
} catch {
  Write-Output "error: $_"
} finally {
  $ErrorActionPreference = 'Continue'
  if ($asSystem) {
    if ($process -and -not $process.HasExited) { $process.Kill() }
  } else {
    # The task, and with it a stored password, goes with the run.
    if (Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue) {
      Stop-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
      Unregister-ScheduledTask -TaskName $taskName -Confirm:$false
    }
    if (Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue) {
      Write-Output "warning: task $taskName is still registered"
    } else {
      Write-Output "== task $taskName unregistered"
    }
  }
  if ($logFile) { $logFile.Dispose() }
  if ($exitFile) { $exitFile.Dispose() }
  if ($keepFile) { $keepFile.Dispose() }
  try { Clear-Runner } catch { Write-Output "note: $_" }
  # SYSTEM's own two files, in its own directory: the user could write what is in them, never
  # their names (delete, rename, or link). The run's directory stays for the user's next run.
  foreach ($name in 'job.log', 'exit-code') { try { [System.IO.File]::Delete((Join-Path $files $name)) } catch { } }
  if ($keep) { try { [System.IO.File]::Delete((Join-Path $files $keep)) } catch { } }
  try { [System.IO.Directory]::Delete($files) } catch { }
  # SYSTEM frees no space: a builder whose disk is nearly full is retired (the run's client
  # sees this line and tags it so that no later run takes it; it then powers itself off).
  $free = (New-Object System.IO.DriveInfo 'C').AvailableFreeSpace / 1GB
  if ($free -lt $minFreeGiB) { Write-Output ('@BUILDER_FULL@ {0:N1} GiB free, less than {1} GiB' -f $free, $minFreeGiB) }
  Remove-Item -Force -Path $taskScript, $environmentFile, "C:\console\active\$run" -ErrorAction SilentlyContinue
  [System.IO.File]::WriteAllText('C:\console\last-activity', $run)
}
# SSM restarts the instance when a script exits with 3010; the true status is in exit-code.
if ($code -eq 3010) { Write-Output 'note: exit status 3010 is reported to SSM as 1'; exit 1 }
exit $code
"##;

/// The part of a Windows job that runs as `console-runner` (or as SYSTEM with `--as-system`):
/// PowerShell's own modules, the run's environment, deleting the user's earlier run
/// directories, identity, fetch, clone, cargo, and collecting and uploading the results (the
/// log and status included). It writes everything to `job.log`; its status goes to
/// `exit-code`, which together with the task's end tells the SYSTEM part that it is done.
const WINDOWS_JOB_BODY: &str = r##"[Environment]::SetEnvironmentVariable('PSModulePath', "$PSHOME\Modules", 'Process')
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# PowerShell's own modules only (above, before any command runs: not the user's Documents
# folder); with --as-system none of the user's settings apply.
$asUser = @AS_USER@
if ($asUser) {
  # The environment SYSTEM made for this run (see the job): every inherited variable is
  # replaced, so nothing of console-runner's saved or volatile variables reaches the build.
  $fixed = Get-Content -LiteralPath 'C:\console\tasks\environment.json' -Raw -Encoding UTF8 | ConvertFrom-Json
  # For the log: what the logon gave (from the user's saved and volatile environment).
  $logonEnvironment = (@('USERPROFILE', 'APPDATA', 'LOCALAPPDATA', 'USERDOMAIN', 'LOGONSERVER') | ForEach-Object { '{0}={1}' -f $_, [Environment]::GetEnvironmentVariable($_) }) -join ' '
  foreach ($name in @([Environment]::GetEnvironmentVariables().Keys)) { [Environment]::SetEnvironmentVariable($name, $null) }
  foreach ($property in $fixed.PSObject.Properties) { [Environment]::SetEnvironmentVariable($property.Name, [string]$property.Value) }
}
$aws = 'C:\Program Files\Amazon\AWSCLIV2\aws.exe'
$git = 'C:\Program Files\Git\cmd\git.exe'
$cargo = 'C:\rust\cargo\bin\cargo.exe'
$sccache = 'C:\rust\cargo\bin\sccache.exe'
$env:RUSTUP_HOME = 'C:\rust\rustup'
$env:CARGO_HOME = 'C:\rust\cargo'
$env:Path = 'C:\rust\cargo\bin;C:\Program Files\Git\cmd;C:\Program Files\Amazon\AWSCLIV2;' + $env:Path
$env:GIT_CONFIG_GLOBAL = 'C:\console\tasks\empty.gitconfig'
$env:CARGO_TERM_COLOR = 'never'
$env:CARGO_INCREMENTAL = '0'
$env:RUSTC_WRAPPER = $sccache
$env:SCCACHE_BUCKET = @BUCKET@
$env:SCCACHE_REGION = @REGION@
$env:SCCACHE_S3_KEY_PREFIX = @CACHE_PREFIX@
$env:SCCACHE_S3_USE_SSL = 'true'
$env:SCCACHE_SERVER_PORT = @SCCACHE_PORT@
# The image's pinned ConPTY pair and libghostty-vt, found the way a developer's PC finds them.
$env:CONSOLE_DEV_CACHE = @DEV_CACHE@
$env:CONSOLE_REQUIRE_PINNED_CONPTY = '1'
if (@REQUIRE_DETACHMENT@) { $env:CONSOLE_REQUIRE_DETACHMENT = '1' }
# The run's directory on its scratch volume (--scratch-volume), if it has one.
@SCRATCH_ENV@
$run = @RUN@
$bucket = @BUCKET@
$runDir = @RUN_DIR@
$files = @RUN_FILES@
$desktop = @DESKTOP@
$wsl = @WSL@
# The checkout and what the run uploads, in the run's own directory; the log and the status
# are SYSTEM's two run files.
$work = Join-Path $runDir 'work'
$results = Join-Path $runDir 'results'
New-Item -ItemType Directory -Force -Path $results | Out-Null
$log = New-Object System.IO.StreamWriter("$files\job.log", $true, (New-Object System.Text.UTF8Encoding $false))
$log.AutoFlush = $true
@SCREEN_LOOP@
$screens = $null
if ($desktop) {
  $screens = [PowerShell]::Create()
  $null = $screens.AddScript($screenLoop).AddArgument("$results\screenshots").AddArgument(@SHOT_EVERY@).AddArgument(@SHOT_MAX@)
  $null = $screens.BeginInvoke()
  # The command's desktop, and where its screenshots go (it may save named ones there too).
  $env:@DESKTOP_VAR@ = @DESKTOP_NAME@
  $env:@SCREENSHOTS_VAR@ = "$results\screenshots"
}
function Invoke-Logged([string]$File, [string[]]$Arguments) {
  $ErrorActionPreference = 'Continue'
  $global:LASTEXITCODE = 1
  & $File @Arguments 2>&1 | ForEach-Object { if ($_ -is [System.Management.Automation.ErrorRecord]) { $log.WriteLine($_.Exception.Message) } else { $log.WriteLine("$_") } }
  $LASTEXITCODE
}
function Invoke-Step([string]$File, [string[]]$Arguments) {
  $status = Invoke-Logged $File $Arguments
  if ($status -ne 0) { throw "$File exited with $status" }
}
function Copy-Results([string]$Sub, [string]$Filter) {
  $target = Join-Path $work 'target'
  $dir = Join-Path $target $Sub
  if (-not (Test-Path $dir)) { return }
  Get-ChildItem -Path $dir -Recurse -File -Filter $Filter | ForEach-Object {
    $dest = Join-Path $results $_.FullName.Substring($target.Length + 1)
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dest) | Out-Null
    Copy-Item -Path $_.FullName -Destination $dest
  }
}
$code = 1
try {
  if ($asUser) {
    # The user's earlier run directories, deleted by the user: SYSTEM never deletes what the
    # user can write. One that cannot be deleted stays until the builder ends.
    foreach ($old in @(Get-ChildItem -LiteralPath 'C:\r' -Directory -Force -ErrorAction SilentlyContinue | Where-Object { $_.Name -match '^\d{8}-\d{6}-[0-9a-f]{4}$' -and $_.Name -ne $run })) {
      $null = Invoke-Logged "$env:SystemRoot\System32\cmd.exe" @('/d', '/c', 'rmdir', '/s', '/q', $old.FullName)
      if (Test-Path -LiteralPath $old.FullName) { $log.WriteLine("note: $($old.FullName) could not be deleted") } else { $log.WriteLine("== earlier run directory deleted: $($old.FullName)") }
    }
  }
  $log.WriteLine('== identity')
  Invoke-Step "$env:SystemRoot\System32\whoami.exe" @('/user', '/groups')
  $log.WriteLine("profile: $env:USERPROFILE")
  if ($asUser) { $log.WriteLine("logon environment (replaced): $logonEnvironment") }
@WSL_SETUP@
  $log.WriteLine("== fetch $run")
  Invoke-Step $aws @('s3', 'cp', "s3://$bucket/bundles/$run.bundle", "$results\src.bundle", '--only-show-errors')
  Invoke-Step $git @('init', '-q', $work)
  Invoke-Step $git @('-C', $work, '-c', 'core.autocrlf=false', 'fetch', '-q', "$results\src.bundle", 'HEAD')
  Invoke-Step $git @('-C', $work, '-c', 'core.autocrlf=false', '-c', 'advice.detachedHead=false', 'checkout', '-q', '--detach', 'FETCH_HEAD')
  Remove-Item -Force -Path "$results\src.bundle"
  Set-Location -Path $work
  Invoke-Step $git @('log', '-1', '--format=== commit %h')
  $config = Join-Path $work '.config\nextest.toml'
  if (-not ((Test-Path $config) -and (Select-String -Path $config -Pattern 'junit' -SimpleMatch -Quiet))) {
    New-Item -ItemType Directory -Force -Path (Join-Path $work '.config') | Out-Null
    Add-Content -Path $config -Encoding ASCII -Value "`n[profile.default.junit]`npath = `"junit.xml`"`n`n[profile.ci.junit]`npath = `"junit.xml`""
  }
  # The user's arguments, one single-quoted string each; never evaluated as code.
  $cargoArgs = @CARGO_ARGS@
  $prepareArgs = @PREPARE_ARGS@
  if ($prepareArgs.Count -gt 0) {
    $log.WriteLine("== cargo $($prepareArgs -join ' ')")
    $code = Invoke-Logged $cargo $prepareArgs
    if ($code -ne 0) { throw "cargo exited with $code" }
  }
  $log.WriteLine("== @PROGRAM_NAME@ $($cargoArgs -join ' ')")
  $started = Get-Date
  $code = Invoke-Logged @PROGRAM@ $cargoArgs
  $log.WriteLine(("== @PROGRAM_NAME@ exited with {0} after {1:N0} s" -f $code, ((Get-Date) - $started).TotalSeconds))
} catch {
  $log.WriteLine("error: $_")
} finally {
  $ErrorActionPreference = 'Continue'
  if ($screens) {
    $screens.Stop()
    $screens.Dispose()
    $shots = @(Get-ChildItem -Path "$results\screenshots" -Filter '*.png' -ErrorAction SilentlyContinue).Count
    $log.WriteLine("== screenshots of the desktop: $shots")
  }
  # No process of the run's WSL distribution outlives it (they are not console-runner's
  # processes, which the job ends, but the WSL VM's).
  if ($wsl) {
    $status = Invoke-Logged @WSL_EXE@ @('--shutdown')
    $log.WriteLine("== wsl --shutdown at the end of the run: exit $status")
  }
  Set-Location -Path 'C:\'
  Copy-Results 'nextest' 'junit.xml'
  Copy-Results 'criterion' '*.json'
  & $sccache --show-stats 2>&1 | ForEach-Object { if ($_ -is [System.Management.Automation.ErrorRecord]) { $_.Exception.Message } else { "$_" } } | Set-Content -Path "$results\sccache.txt" -Encoding ASCII
@FINISH_RUN@
}
exit $code
"##;

/// PowerShell, a Windows job's body: the screenshot loop of a desktop job (a runspace that saves the
/// desktop to `screenshots\` of the results; see "Desktop builders").
const PS_SCREEN_LOOP: &str = r##"# A desktop job's screenshots: the whole desktop every few seconds, kept when it changed, in
# screenshots\ of the results. A background runspace of this process; it ends with the job.
$screenLoop = {
  param([string]$Dir, [int]$Every, [int]$Most)
  Add-Type -AssemblyName System.Windows.Forms, System.Drawing
  New-Item -ItemType Directory -Force -Path $Dir | Out-Null
  $sha = [System.Security.Cryptography.SHA256]::Create()
  $clock = [System.Diagnostics.Stopwatch]::StartNew()
  $last = ''
  $count = 0
  while ($count -lt $Most) {
    try {
      $area = [System.Windows.Forms.SystemInformation]::VirtualScreen
      $bitmap = New-Object System.Drawing.Bitmap $area.Width, $area.Height
      $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
      $graphics.CopyFromScreen($area.Left, $area.Top, 0, 0, $bitmap.Size)
      $png = New-Object System.IO.MemoryStream
      $bitmap.Save($png, [System.Drawing.Imaging.ImageFormat]::Png)
      $graphics.Dispose()
      $bitmap.Dispose()
      $bytes = $png.ToArray()
      $hash = [Convert]::ToBase64String($sha.ComputeHash($bytes))
      if ($hash -ne $last) {
        $count++
        $last = $hash
        $name = '{0:D3}-{1:D5}s.png' -f $count, [int]$clock.Elapsed.TotalSeconds
        [System.IO.File]::WriteAllBytes((Join-Path $Dir $name), $bytes)
      }
    } catch {
      if (-not (Test-Path -LiteralPath (Join-Path $Dir 'error.txt'))) { Set-Content -LiteralPath (Join-Path $Dir 'error.txt') -Value "$_" }
    }
    Start-Sleep -Seconds $Every
  }
}"##;

/// PowerShell, a Windows job's body (inside its `finally`): writes `exit-code` and uploads the
/// run's results, log, and status with this process's own credentials.
const PS_FINISH_RUN: &str = r##"  # exit-code is a run file: SYSTEM made it and keeps it open for reading, so it is opened as
  # it is (no re-creation) and shared for reading and writing.
  try {
    $exitStream = New-Object System.IO.FileStream("$files\exit-code", 'Open', 'Write', 'ReadWrite')
    $exitBytes = [System.Text.Encoding]::ASCII.GetBytes("$code")
    $exitStream.SetLength(0)
    $exitStream.Write($exitBytes, 0, $exitBytes.Length)
    $exitStream.Dispose()
  } catch {
    $log.WriteLine("error: writing exit-code: $_")
  }
  $log.WriteLine('== uploading the results')
  # The log is closed first: the CLI cannot read a file that is still open for writing. This
  # process uploads everything the run's client downloads; SYSTEM uploads nothing.
  $log.Close()
  $uploadOutput = @()
  $uploaded = 0
  foreach ($upload in @(
      @('s3', 'cp', $results, "s3://$bucket/results/$run/", '--recursive', '--no-follow-symlinks', '--only-show-errors'),
      @('s3', 'cp', "$files\job.log", "s3://$bucket/results/$run/job.log", '--only-show-errors'),
      @('s3', 'cp', "$files\exit-code", "s3://$bucket/results/$run/exit-code", '--only-show-errors'))) {
    $global:LASTEXITCODE = 1
    $uploadOutput += & $aws @upload 2>&1 | ForEach-Object { if ($_ -is [System.Management.Automation.ErrorRecord]) { $_.Exception.Message } else { "$_" } }
    if ($LASTEXITCODE -ne 0) { $uploaded = $LASTEXITCODE }
  }
  if ($uploaded -ne 0) {
    $log = New-Object System.IO.StreamWriter("$files\job.log", $true, (New-Object System.Text.UTF8Encoding $false))
    $uploadOutput | ForEach-Object { $log.WriteLine($_) }
    $log.WriteLine("warning: uploading the results failed ($uploaded)")
    $log.Close()
  }"##;

/// PowerShell, a Windows job's body as `console-runner`, with `--wsl` (see "WSL builders"): every
/// distribution the user registered in an earlier run is unregistered (which deletes its disk,
/// in that run's directory), and this run imports a fresh [`WSL_DISTRO`] from the image's pinned
/// root file system into its own directory, adds the default user [`WSL_USER`] (not root, no
/// sudo), and names the distribution to the command in [`WSL_DISTRO_VAR`].
const PS_WSL_SETUP: &str = r##"  if ($wsl) {
    # WSL2 (--wsl): a fresh distribution for this run, imported by this user.
    $env:WSL_UTF8 = '1'
    $wslExe = @WSL_EXE@
    $log.WriteLine('== WSL: a fresh ' + @DISTRO@ + ' for this run')
    Invoke-Step $wslExe @('--version')
    # On a reused builder, the WSL settings an earlier run left in the profile (they shape every
    # later VM of the user) go first, and the VM stops, so that the next one starts without them.
    foreach ($config in '.wslconfig', '.wslgconfig') {
      Remove-Item -LiteralPath (Join-Path $env:USERPROFILE $config) -Force -ErrorAction SilentlyContinue
      if (Test-Path -LiteralPath (Join-Path $env:USERPROFILE $config)) { throw "$config could not be deleted" }
    }
    Invoke-Step $wslExe @('--shutdown')
    # The user's distributions (none: wsl.exe says so and exits non-zero); a name has no space.
    $registered = & {
      $ErrorActionPreference = 'Continue'
      $global:LASTEXITCODE = 1
      $names = @(& $wslExe --list --quiet 2>$null | ForEach-Object { "$_".Trim() } | Where-Object { $_ -and $_ -notmatch '\s' })
      if ($LASTEXITCODE -eq 0) { $names }
    }
    foreach ($name in @($registered)) { Invoke-Step $wslExe @('--unregister', $name) }
    Invoke-Step $wslExe @('--import', @DISTRO@, "$runDir\wsl", @ROOTFS@, '--version', '2')
    # --exec runs a program without a shell, so without a login shell's PATH: full paths.
    Invoke-Step $wslExe @('--distribution', @DISTRO@, '--user', 'root', '--exec', '/usr/sbin/useradd', '--create-home', '--shell', '/bin/bash', '@WSL_USER@')
    Invoke-Step $wslExe @('--distribution', @DISTRO@, '--user', 'root', '--exec', '/bin/sh', '-c', 'printf ''\n[user]\ndefault=@WSL_USER@\n'' >> /etc/wsl.conf')
    Invoke-Step $wslExe @('--terminate', @DISTRO@)
    Invoke-Step $wslExe @('--distribution', @DISTRO@, '--exec', '/usr/bin/id')
    Invoke-Step $wslExe @('--distribution', @DISTRO@, '--exec', '/usr/bin/uname', '-a')
    $env:@DISTRO_VAR@ = @DISTRO@
  }"##;

/// PowerShell, SYSTEM, the `windows-wsl` image's part of the bake (after the developer cache is
/// made): the pinned Ubuntu root file system into the developer cache (read-only for the user),
/// the WSL features, and the pinned WSL package. The features take effect at the next boot
/// ([`PS_WSL_RESTART`]).
const PS_WSL_INSTALL: &str = r##"Write-Output '== WSL @WSL_VERSION@ and Ubuntu 24.04 (@ROOTFS_VERSION@) for --wsl runs (the windows-wsl image)'
New-Item -ItemType Directory -Force -Path (Split-Path -Parent @ROOTFS@) | Out-Null
Get-Pinned '@ROOTFS_URL@' '@ROOTFS_SHA@' @ROOTFS@
foreach ($feature in @FEATURES@) {
  $enabled = Enable-WindowsOptionalFeature -Online -FeatureName $feature -All -NoRestart
  Write-Output "feature ${feature}: enabled, restart needed $($enabled.RestartNeeded)"
}
Get-Pinned '@WSL_URL@' '@WSL_SHA@' "$dl\wsl.msi"
Install-Package "$system\msiexec.exe" @('/i', "$dl\wsl.msi", '/qn', '/norestart')"##;

/// PowerShell, SYSTEM, the end of the first part of the `windows-wsl` bake: records the boot
/// time and restarts the instance in 30 seconds (after this command has reported), so that the
/// WSL features take effect; [`bake_wsl_restarted`] tells the client when it has, and
/// [`bake_wsl_finish`] completes the bake.
const PS_WSL_RESTART: &str = r##"Write-Output '== restart: the WSL features take effect at the next boot; the bake continues after it'
$boot = (Get-CimInstance -ClassName Win32_OperatingSystem).LastBootUpTime.ToUniversalTime().ToString('o')
Set-Content -Path 'C:\console\bake-boot' -Value $boot
# Windows refuses a restart while the guard's backstop shutdown is pending; it is cancelled (the
# guard sets it again after the restart).
& { $ErrorActionPreference = 'Continue'; & "$system\shutdown.exe" /a 2>&1 | Out-Null }
& "$system\shutdown.exe" /r /t 30 /c 'console bake: restart for the WSL features'
Write-Output "== restart requested (booted $boot)"
"##;

/// PowerShell, SYSTEM, the second part of the `windows-wsl` bake ([`bake_wsl_finish`]).
const PS_WSL_FINISH: &str = r##"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$system = "$env:SystemRoot\System32"
function Invoke-Native([string]$File, [string[]]$Arguments) {
  $ErrorActionPreference = 'Continue'
  $global:LASTEXITCODE = 1
  & $File @Arguments 2>&1 | ForEach-Object { if ($_ -is [System.Management.Automation.ErrorRecord]) { $_.Exception.Message } else { "$_" } }
  if ($LASTEXITCODE -ne 0) { throw "$File exited with $LASTEXITCODE" }
}
Write-Output '== WSL after the restart: the features are on, the hypervisor runs, the package is the pinned one'
foreach ($feature in @FEATURES@) {
  $state = "$((Get-WindowsOptionalFeature -Online -FeatureName $feature).State)"
  Write-Output "feature ${feature}: $state"
  if ($state -ne 'Enabled') { throw "the feature $feature is $state after the restart" }
}
# For the log: whether Windows' own hypervisor started at this boot (WSL2 runs on it; the first
# WSL run shows whether it works). HypervisorPresent alone says little: EC2's hypervisor counts.
$booted = (Get-CimInstance -ClassName Win32_OperatingSystem).LastBootUpTime
$launch = @(Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Microsoft-Windows-Hyper-V-Hypervisor'; StartTime = $booted } -ErrorAction SilentlyContinue | Select-Object -First 3)
Write-Output "hypervisor present: $((Get-CimInstance -ClassName Win32_ComputerSystem).HypervisorPresent)"
foreach ($entry in $launch) { Write-Output ('hypervisor event {0}: {1}' -f $entry.Id, ($entry.Message -split "`n")[0]) }
if ($launch.Count -eq 0) { Write-Output 'note: no Hyper-V hypervisor event since the boot' }
$version = (Get-Item -LiteralPath @WSL_EXE@).VersionInfo.ProductVersion
Write-Output "wsl.exe: $version"
if ("$version" -ne '@WSL_VERSION@') { throw "wsl.exe is $version, not the pinned @WSL_VERSION@" }
$rootfs = (Get-FileHash -Algorithm SHA256 -LiteralPath @ROOTFS@).Hash.ToLowerInvariant()
if ($rootfs -ne '@ROOTFS_SHA@') { throw "the root file system has sha256 $rootfs, not the pinned one" }
Write-Output "root file system: @ROOTFS_SHA@ (pinned)"
Remove-Item -Force -LiteralPath 'C:\console\bake-boot'
@FINISH@"##;

/// PowerShell, SYSTEM, the end of every Windows bake: EC2Launch reset (so that user data runs
/// on every builder launched from the image), the downloads deleted, the markers as a builder
/// expects them, the volume's cache written.
const PS_BAKE_FINISH: &str = r##"Write-Output '== EC2Launch reset (user data runs again on instances launched from the image)'
Invoke-Native "$env:ProgramFiles\Amazon\EC2Launch\EC2Launch.exe" @('reset', '-c')
# SYSTEM's downloads (a directory only SYSTEM and Administrators can change).
& { $ErrorActionPreference = 'Continue'; & "$system\cmd.exe" /d /c rmdir /s /q 'C:\console\dl' 2>&1 | Out-Null }
if (Test-Path -LiteralPath 'C:\console\dl') { throw 'C:\console\dl could not be deleted' }
Remove-Item -Force -Path 'C:\console\active\bake'
Set-Content -Path 'C:\console\last-activity' -Value 'bake'
Write-VolumeCache -DriveLetter C
Write-Output '== image ready'
"##;

const LINUX_BAKE: &str = r##"set -Eeuo pipefail
# One output stream: SSM logs stdout and stderr separately, which would reorder lines.
exec 2>&1
# A failing command ends the bake, and says which one it was.
trap 'echo "bake failed: line $LINENO: $BASH_COMMAND (exit $?)"' ERR
# SSM can be online before cloud-init has run the user data (the guard) and released apt.
cloud-init status --wait > /dev/null || echo "warning: cloud-init reported errors"
export DEBIAN_FRONTEND=noninteractive
dl=/var/console/dl
mkdir -p /var/console/active "$dl"
touch /var/console/active/bake /var/console/last-activity
fetch() {
  curl -fsSL --retry 3 --retry-delay 5 -o "$3" "$1"
  echo "$2  $3" | sha256sum --check --strict --quiet - || { echo "sha256 mismatch for $1" >&2; exit 1; }
}
tool() {
  mkdir -p "$dl/$2"
  tar -xzf "$1" -C "$dl/$2"
  install -m 0755 "$(find "$dl/$2" -type f -name "$2" -print -quit)" "/opt/cargo/bin/$2"
}
@STOP_RUNNER@
echo "== apt packages"
apt-get -o DPkg::Lock::Timeout=600 update -q
apt-get -o DPkg::Lock::Timeout=600 install -y -q --no-install-recommends \
  build-essential pkg-config git bash zsh fish unzip curl ca-certificates musl-tools xz-utils \
  @CROSS_PACKAGES@
echo "== GPUI build dependencies"
apt-get -o DPkg::Lock::Timeout=600 install -y -q --no-install-recommends @GPUI_PACKAGES@
echo "== desktop runs: displays, lavapipe, AT-SPI, input methods, fonts"
apt-get -o DPkg::Lock::Timeout=600 install -y -q --no-install-recommends @DESKTOP_PACKAGES@
echo "== scenario programs"
apt-get -o DPkg::Lock::Timeout=600 install -y -q --no-install-recommends @SCENARIO_PACKAGES@
echo "== PowerShell @PWSH_VERSION@"
fetch '@PWSH_URL@' '@PWSH_SHA@' "$dl/pwsh.tar.gz"
# Root's, read-only for runner: the archive's own owners and modes are not kept.
install -d -m 0755 /opt/microsoft /opt/microsoft/powershell /opt/microsoft/powershell/7
tar -xzf "$dl/pwsh.tar.gz" -C /opt/microsoft/powershell/7 --no-same-owner --no-same-permissions
chown -R -h root:root /opt/microsoft
chmod -R go-w /opt/microsoft
chmod 0755 /opt/microsoft/powershell/7/pwsh
ln -sfn /opt/microsoft/powershell/7/pwsh /usr/local/bin/pwsh
echo "== AWS CLI @AWS_VERSION@"
fetch '@AWS_URL@' '@AWS_SHA@' "$dl/awscli.zip"
unzip -q "$dl/awscli.zip" -d "$dl"
"$dl/aws/install" --install-dir /usr/local/aws-cli --bin-dir /usr/local/bin --update
echo "== Rust @TOOLCHAIN@"
export RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
fetch '@RUSTUP_URL@' '@RUSTUP_SHA@' "$dl/rustup-init"
chmod 0755 "$dl/rustup-init"
"$dl/rustup-init" @RUSTUP_ARGS@
echo "== cargo-nextest, cargo-deny, sccache"
fetch '@NEXTEST_URL@' '@NEXTEST_SHA@' "$dl/nextest.tar.gz"
tool "$dl/nextest.tar.gz" cargo-nextest
fetch '@DENY_URL@' '@DENY_SHA@' "$dl/deny.tar.gz"
tool "$dl/deny.tar.gz" cargo-deny
fetch '@SCCACHE_URL@' '@SCCACHE_SHA@' "$dl/sccache.tar.gz"
tool "$dl/sccache.tar.gz" sccache
cat > /opt/cargo/config.toml <<'CONSOLE_CONFIG_EOF'
# Cross linker for the other Linux architecture (C dependencies use the same compiler).
[target.@CROSS_TARGET@]
linker = "@CROSS_GCC@"
CONSOLE_CONFIG_EOF
cat > /etc/profile.d/console-rust.sh <<'CONSOLE_PROFILE_EOF'
export RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
export PATH=/opt/cargo/bin:$PATH
CONSOLE_PROFILE_EOF
echo "== versions"
export PATH=/opt/cargo/bin:$PATH
rustc --version
cargo --version
cargo nextest --version
cargo deny --version
sccache --version
aws --version
git --version
zsh --version
fish --version
@CROSS_GCC@ --version
rustup target list --installed
echo "== guard (installed by the user data; enabled, so it runs on every boot)"
systemctl is-enabled console-guard.timer
systemctl list-timers console-guard.timer --no-pager
echo "== user runner (no sudo rights)"
id runner > /dev/null 2>&1 || useradd --create-home --shell /bin/bash runner
id runner
echo "== the desktop runs' tools, checked as the runs use them (every check says why it failed)"
# A subshell: the checks' own exit ends only it. runner's processes of the sway check are gone
# before the build below (stop_runner).
(
@DESKTOP_CHECK@
) || { echo "bake failed: the desktop runs' tools (see the checks above)"; exit 1; }
stop_runner || { echo "processes of runner are left after the desktop checks"; exit 1; }
echo "== the toolchain: root's, read-only for runner, except the cargo caches"
# What every run executes (/opt/rustup, /opt/cargo/bin) and the cargo configuration every run
# reads (/opt/cargo/config.toml, and /opt/cargo/config, a hard link to it so that runner cannot
# create the legacy name; cargo sees one file under both names and does not warn) belong to
# root. runner may add entries to /opt/cargo (cargo's registry and git caches and lock files):
# the directory is its group's and sticky, so runner cannot rename or delete root's entries.
ln -f /opt/cargo/config.toml /opt/cargo/config
chown -R -h root:root /opt/rustup /opt/cargo
chmod -R go-w /opt/rustup /opt/cargo
chgrp runner /opt/cargo
chmod 1775 /opt/cargo
install -d -o runner -g runner -m 0755 /opt/cargo/registry /opt/cargo/git
# cargo's lock files and cache index in CARGO_HOME are runner's to make, as cargo needs them.
rm -f /opt/cargo/.package-cache /opt/cargo/.package-cache-mutate /opt/cargo/.global-cache
echo "== Console at @COMMIT@: built by runner (cargo fetch, cargo xtask vt), checked and installed by root"
# runner builds in a new directory of its own, which root never deletes or walks; the bundle is
# root's.
bake=/var/console/bake
install -d -o runner -g runner -m 0700 "$bake"
aws s3 cp @BUNDLE_URL@ "$dl/src.bundle" --region @REGION@ --only-show-errors
chmod 0644 "$dl/src.bundle"
# The code of the repository (xtask, the dependencies' build scripts, Zig) runs as runner only.
sudo -u runner -H env RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:@ROOT_PATH@ \
  CARGO_TERM_COLOR=never CONSOLE_DEV_CACHE="$bake/stage" bash -euo pipefail -c '
cd "$1"
git init -q src
git -C src fetch -q "$2" HEAD
git -C src -c advice.detachedHead=false checkout -q --detach FETCH_HEAD
cd src
shift 2
/opt/cargo/bin/cargo fetch --locked
/opt/cargo/bin/cargo "$@"' build "$bake" "$dl/src.bundle" @VT_ARGS@
# No process of runner may change what root copies.
stop_runner || { echo "processes of runner are left; what it built is not taken"; exit 1; }
# The developer cache: root's, read-only for runner. Only plain files and directories are taken,
# and only what a build uses: the static library (`lib/` also holds the shared library and its
# version links, which nothing here uses), its headers, its stamp.
install -d -m 0755 -o root -g root @DEV_CACHE@ @DEV_CACHE@/vt
install_vt() {
  local name=$1 stamp=$2 lib=$3
  local from="$bake/stage/vt/$name" to="@DEV_CACHE@/vt/$name" odd dir
  # Every directory on the way is a real one (a link there would redirect the copy), and what
  # is taken holds plain files and directories only; cp -P never follows a link either.
  for dir in "$bake/stage" "$bake/stage/vt" "$from" "$from/lib"; do
    if [ -L "$dir" ] || [ ! -d "$dir" ]; then echo "unsafe: $dir is not a plain directory"; exit 1; fi
  done
  odd=$(find "$from/lib/$lib" "$from/include" "$from/console-vt.stamp" ! -type f ! -type d -print -quit)
  if [ -n "$odd" ]; then echo "unsafe: $odd is not a plain file or directory"; exit 1; fi
  rm -rf "$to"
  install -d -m 0755 "$to" "$to/lib"
  cp -P --no-preserve=all "$from/lib/$lib" "$to/lib/"
  cp -R -P --no-preserve=all "$from/include" "$from/console-vt.stamp" "$to/"
  echo "$stamp  $to/console-vt.stamp" | sha256sum --check --strict --quiet - \
    || { echo "vt: the stamp of $name is not the stamp of the pinned inputs"; exit 1; }
  [ -f "$to/lib/$lib" ] || { echo "vt: $to/lib/$lib is missing"; exit 1; }
  echo "vt: $to, $lib sha256 $(sha256sum "$to/lib/$lib" | cut -d' ' -f1)"
}
@VT_INSTALLS@
chown -R -h root:root @DEV_CACHE@
chmod -R go-w @DEV_CACHE@
# runner empties its build directory itself; root removes only the empty directory (rmdir
# fails if anything is left).
sudo -u runner -H find "$bake" -mindepth 1 -delete
rmdir "$bake"
echo "== runner's home and crontab: reset after the build"
stop_runner || { echo "processes of runner are left after the build"; exit 1; }
sudo -u runner -H bash -c 'find "$HOME" -mindepth 1 -delete && cp -a /etc/skel/. "$HOME/"'
echo "== PowerShell started once as runner and as root (its per-user first-start files)"
sudo -u runner -H /usr/local/bin/pwsh -NoProfile -NonInteractive -Command exit
/usr/local/bin/pwsh -NoProfile -NonInteractive -Command exit
stop_runner || { echo "processes of runner are left after its PowerShell start"; exit 1; }
sudo -u runner -H ls -A /home/runner
echo "== hydration at boot: PowerShell's files, read once in the background (console-hydrate.service, root)"
# A builder's volume is restored from the image lazily: the first read of each block waits for
# the network, which makes the first start of PowerShell on a new builder take seconds. The
# service reads the trees once at every boot, at the lowest priority; no run waits for it. It
# only reads root's trees that runner cannot write (checked below with /opt/microsoft), follows
# no link, and writes only its log.
cat > /usr/local/sbin/console-hydrate <<'CONSOLE_HYDRATE_EOF'
@HYDRATE@
CONSOLE_HYDRATE_EOF
chmod 0755 /usr/local/sbin/console-hydrate
cat > /etc/systemd/system/console-hydrate.service <<'CONSOLE_UNIT_EOF'
[Unit]
Description=Console builder: read the files runs start first once at boot (hydration)
[Service]
Type=oneshot
ExecStart=/usr/local/sbin/console-hydrate
Nice=19
IOSchedulingClass=idle
[Install]
WantedBy=multi-user.target
CONSOLE_UNIT_EOF
systemctl daemon-reload
systemctl enable console-hydrate.service
# Once now, as a check (the files are local on this instance, so it is quick).
systemctl start console-hydrate.service
cat /var/console/hydrate.log
grep -q '^done ' /var/console/hydrate.log || { echo "bake failed: the hydration did not finish"; exit 1; }
rm -f /var/console/hydrate.log
echo "== root's PATH (jobs, guard), the guard's markers, the toolchain, the developer cache: owned by root, not writable by runner"
# Positive controls: a directory runner owns, and runner's own cargo cache, must be found unsafe
# by the same tests.
control=$(mktemp -d /var/console/control.XXXXXX)
chown runner "$control"
[ "$(stat -L -c %U "$control")" != root ] || { echo "the check does not detect runner's ownership"; exit 1; }
rm -rf "$control"
sudo -u runner test -w /opt/cargo/registry || { echo "the check does not detect runner's access"; exit 1; }
echo "control: a directory runner owns, and /opt/cargo/registry (runner's cargo cache, as intended), are detected"
for dir in $(echo '@ROOT_PATH@' | tr ':' ' ') /var/console /var/console/active @DEV_CACHE@ /opt/rustup /opt/cargo/bin; do
  probe=$dir
  while [ ! -e "$probe" ]; do probe=$(dirname "$probe"); done
  if [ "$(stat -L -c %U "$probe")" != root ] || sudo -u runner test -w "$probe"; then
    echo "unsafe: runner owns or can write $probe (checked for $dir)"
    exit 1
  fi
  echo "ok: $dir ($probe: owner root, not writable by runner)"
done
# Every entry root's, its group root, and no file or directory writable by group or others (a
# symbolic link's own mode is always rwxrwxrwx and means nothing).
bad=$(find @DEV_CACHE@ /opt/rustup /opt/cargo/bin /opt/cargo/config /opt/cargo/config.toml /opt/microsoft \( ! -user root -o ! -group root -o \( ! -type l -perm /022 \) \) -print -quit)
if [ -n "$bad" ]; then
  echo "unsafe: $bad is not root's or is writable by its group or others"
  exit 1
fi
echo "ok: everything in @DEV_CACHE@, /opt/rustup, /opt/cargo/bin, the cargo configuration, and PowerShell (/opt/microsoft) is root's and not writable by others"
[ "$(stat -c '%U %a' /opt/cargo)" = 'root 1775' ] || { echo "unsafe: /opt/cargo is not root's and sticky"; exit 1; }
if sudo -u runner mv /opt/cargo/config.toml /opt/cargo/moved.toml 2> /dev/null; then
  echo "unsafe: runner can rename /opt/cargo/config.toml"
  exit 1
fi
if sudo -u runner rm -f /opt/cargo/config 2> /dev/null; then
  echo "unsafe: runner can delete /opt/cargo/config"
  exit 1
fi
echo "ok: /opt/cargo is root's and sticky; runner can neither rename nor delete root's entries in it"
echo "== runner: no process and no crontab in the image"
stop_runner || { echo "processes of runner are left"; exit 1; }
if crontab -l -u runner > /dev/null 2>&1 || [ -e /var/spool/cron/crontabs/runner ]; then
  echo "unsafe: runner has a crontab"
  exit 1
fi
echo "ok: runner has no process and no crontab"
apt-get clean
rm -rf /var/lib/apt/lists/* "$dl"
rm -f /var/console/active/bake
touch /var/console/last-activity
sync
echo "== image ready"
"##;

/// The hydration script of a Linux image (`/usr/local/sbin/console-hydrate`, run at every boot
/// by `console-hydrate.service`, at the lowest CPU and I/O priority): reads the trees of
/// [`LINUX_HYDRATE_TREES`] once, regular files only, following no link, and logs per tree how
/// much and when to `/var/console/hydrate.log` (the Linux counterpart of [`HYDRATE`]).
const SH_HYDRATE: &str = r##"#!/bin/bash
# Console builder: hydration at boot (console-hydrate.service, root, lowest priority; no run
# waits for it). Reads the files runs start first once, so that their first start on a new
# builder does not wait for the lazy restore of the volume. It only reads, follows no link, and
# writes only its log.
export PATH=@ROOT_PATH@
log=/var/console/hydrate.log
mkdir -p /var/console
uptime_s() { cut -d ' ' -f 1 /proc/uptime; }
: > "$log"
echo "start: $(uptime_s) s after boot" >> "$log"
for tree in @TREES@; do
  [ -d "$tree" ] || { echo "$tree: does not exist" >> "$log"; continue; }
  started=$(uptime_s)
  bytes=$(find -P "$tree" -xdev -type f -print0 | xargs -0 -r cat 2> /dev/null | wc -c)
  echo "$tree: $((bytes / 1048576)) MiB from $started s, done $(uptime_s) s after boot" >> "$log"
done
echo "done $(uptime_s) s after boot" >> "$log"
"##;

/// What a Linux builder reads once at every boot ([`SH_HYDRATE`]): PowerShell 7, the largest
/// program the tests start (its first start on a new builder took longer than the kernel
/// tests' start-up windows).
pub const LINUX_HYDRATE_TREES: &[&str] = &["/opt/microsoft/powershell/7"];

/// The hydration script of the Windows image (`C:\console\hydrate.ps1`, task
/// `console-hydrate`; see "Hydration at boot"). The bake writes `$trees` above it.
const HYDRATE: &str = r##"# Console builder: hydration at boot (task console-hydrate: at startup, as SYSTEM, below-normal
# priority, in the background; no run waits for it). A new builder's volume is restored from
# its image lazily: the first read of each block is a network fetch, which made the first start
# of PowerShell take half a minute. This reads the files runs start first once, several trees at a
# time, and logs what it read and when. It only reads: it writes nothing but its log, follows no
# link, and reads only the trees in $trees, which the bake checked console-runner cannot write.
$ErrorActionPreference = 'Continue'
$log = 'C:\console\hydrate.log'
function Get-SinceBoot { '{0:N1} s after boot' -f ([Environment]::TickCount / 1000) }
function Write-HydrateLog([string]$Text) { [System.IO.File]::AppendAllText($log, "$Text`r`n") }
[System.IO.File]::WriteAllText($log, '')
Write-HydrateLog ('start: {0} trees, {1}' -f $trees.Count, (Get-SinceBoot))
$readTree = {
  param([string]$Tree)
  $clock = [Diagnostics.Stopwatch]::StartNew()
  $buffer = New-Object byte[] 1048576
  $files = 0
  $bytes = [long]0
  $pending = New-Object 'System.Collections.Generic.Stack[string]'
  $pending.Push($Tree)
  while ($pending.Count -gt 0) {
    $path = $pending.Pop()
    try { $attributes = [IO.File]::GetAttributes($path) } catch { continue }
    if ($attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
    if ($attributes -band [IO.FileAttributes]::Directory) {
      try { foreach ($entry in [IO.Directory]::GetFileSystemEntries($path)) { $pending.Push($entry) } } catch { }
      continue
    }
    try {
      $stream = New-Object IO.FileStream($path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]'ReadWrite, Delete', 1048576, [IO.FileOptions]::SequentialScan)
      try { while (($read = $stream.Read($buffer, 0, $buffer.Length)) -gt 0) { $bytes += $read } } finally { $stream.Dispose() }
      $files++
    } catch { }
  }
  '{0}: {1} files, {2:N0} MiB in {3:N1} s, done {4:N1} s after boot' -f $Tree, $files, ($bytes / 1MB), $clock.Elapsed.TotalSeconds, ([Environment]::TickCount / 1000)
}
$pool = [RunspaceFactory]::CreateRunspacePool(1, @HYDRATE_READERS@)
$pool.Open()
$readers = @(foreach ($tree in $trees) {
  $shell = [PowerShell]::Create()
  $shell.RunspacePool = $pool
  $null = $shell.AddScript($readTree).AddArgument([Environment]::ExpandEnvironmentVariables($tree))
  New-Object PSObject -Property @{ Shell = $shell; Handle = $shell.BeginInvoke() }
})
foreach ($reader in $readers) {
  try { foreach ($line in $reader.Shell.EndInvoke($reader.Handle)) { Write-HydrateLog "$line" } } catch { Write-HydrateLog "error: $_" }
  $reader.Shell.Dispose()
}
$pool.Close()
Write-HydrateLog ('done: {0}' -f (Get-SinceBoot))
"##;

const WINDOWS_BAKE: &str = r##"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
# Every program is called by its full path. The machine Path gets only what the installers add
# and Neovim's bin (what a shell session of the user finds by name); SYSTEM looks nothing up on
# it, and the checks below fail the bake if console-runner could write any of its entries.
$system = "$env:SystemRoot\System32"
$cargoBin = 'C:\rust\cargo\bin'
$powershell = "$system\WindowsPowerShell\v1.0\powershell.exe"
function Invoke-Native([string]$File, [string[]]$Arguments) {
  $ErrorActionPreference = 'Continue'
  $global:LASTEXITCODE = 1
  & $File @Arguments 2>&1 | ForEach-Object { if ($_ -is [System.Management.Automation.ErrorRecord]) { $_.Exception.Message } else { "$_" } }
  if ($LASTEXITCODE -ne 0) { throw "$File exited with $LASTEXITCODE" }
}
function Test-Entry([string]$Entry) {
  # Whether a directory entry exists (a link counts, whatever it points at).
  try { $null = [IO.File]::GetAttributes($Entry); return $true } catch { return $false }
}
function Start-RunnerTask([string]$Name, [string]$Script, [int]$Minutes) {
  # A password task for console-runner, run level Limited, like every run's (see the job).
  $action = New-ScheduledTaskAction -Execute $powershell -Argument "-NoProfile -NonInteractive -File $Script"
  $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes $Minutes)
  $password = New-Password
  Set-LocalUser -Name 'console-runner' -Password (ConvertTo-SecureString -String $password -AsPlainText -Force)
  Register-ScheduledTask -TaskName $Name -Action $action -Settings $settings -User 'console-runner' -Password $password -RunLevel Limited -Force | Out-Null
  Remove-Variable -Name password
  Start-ScheduledTask -TaskName $Name
}
function Invoke-RunnerScript([string]$Name, [string]$Script, [int]$Minutes) {
  # Runs $Script as console-runner (Start-RunnerTask) and waits until its task has ended.
  $path = "C:\console\tasks\$Name.ps1"
  Set-Content -Path $path -Value $Script -Encoding UTF8
  $since = (Get-Date).AddSeconds(-5)
  Start-RunnerTask $Name $path $Minutes
  $deadline = (Get-Date).AddMinutes($Minutes + 1)
  while ($true) {
    Start-Sleep -Seconds 2
    $info = Get-ScheduledTaskInfo -TaskName $Name
    if ($info.LastRunTime -ge $since -and (Get-ScheduledTask -TaskName $Name).State -ne 'Running') { break }
    if ((Get-Date) -gt $deadline) { throw "the task $Name of console-runner did not end" }
  }
  Unregister-ScheduledTask -TaskName $Name -Confirm:$false
  Remove-Item -Force -Path $path
  Write-Output ('task {0}: result 0x{1:X8}' -f $Name, $info.LastTaskResult)
}
function Remove-SystemDirectory([string]$Path) {
  # Deletes a directory only SYSTEM and Administrators can change (the user can create no
  # entry in it, so nothing in it is a link the user made); never one the user can write.
  $ErrorActionPreference = 'Continue'
  & "$system\cmd.exe" /d /c rmdir /s /q $Path 2>&1 | Out-Null
  if (Test-Entry $Path) { throw "$Path could not be deleted" }
}
@STOP_RUNNER@
@RUN_FILE@
@NEW_PASSWORD@
Write-Output '== guard (installed by the user data; runs at startup and every minute)'
$deadline = (Get-Date).AddMinutes(10)
while (-not (Get-ScheduledTask -TaskName 'console-guard' -ErrorAction SilentlyContinue)) {
  if ((Get-Date) -gt $deadline) { throw 'the user data did not install the guard task' }
  Start-Sleep -Seconds 5
}
foreach ($trigger in (Get-ScheduledTask -TaskName 'console-guard').Triggers) {
  $duration = $trigger.Repetition.Duration
  if (-not $duration) { $duration = 'indefinitely' }
  Write-Output ('{0}: every {1}, for {2}' -f $trigger.CimClass.CimClassName, $trigger.Repetition.Interval, $duration)
}
$dl = 'C:\console\dl'
New-Item -ItemType Directory -Force -Path 'C:\console\active', $dl, $cargoBin | Out-Null
New-Item -ItemType File -Force -Path 'C:\console\active\bake' | Out-Null
Set-Content -Path 'C:\console\last-activity' -Value 'bake'
function Get-Pinned([string]$Url, [string]$Sha256, [string]$File) {
  Invoke-WebRequest -UseBasicParsing -Uri $Url -OutFile $File
  $actual = (Get-FileHash -Algorithm SHA256 -Path $File).Hash.ToLowerInvariant()
  if ($actual -ne $Sha256) { throw "sha256 mismatch for ${Url}: expected $Sha256, got $actual" }
}
function Install-Package([string]$File, [string[]]$Arguments) {
  $process = Start-Process -FilePath $File -ArgumentList $Arguments -PassThru
  $null = $process.Handle
  $process.WaitForExit()
  if (@(0, 3010) -notcontains $process.ExitCode) { throw "$File exited with $($process.ExitCode)" }
}
function Add-MachinePath([string]$Dir) {
  # Appended to the machine Path, which stays an expandable string (as installers keep it).
  $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $true)
  try {
    $path = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    if (@($path -split ';' | ForEach-Object { $_.Trim().TrimEnd('\') }) -notcontains $Dir.TrimEnd('\')) {
      $key.SetValue('Path', $path.TrimEnd(';') + ';' + $Dir, [Microsoft.Win32.RegistryValueKind]::ExpandString)
    }
  } finally {
    $key.Close()
  }
}
function Assert-Version([string]$File, [string]$Expected) {
  # The first line of `$File --version` must be $Expected (the pinned version).
  $first = "$(@(Invoke-Native $File @('--version'))[0])".Trim()
  Write-Output $first
  if ($first -ne $Expected) { throw "$File --version says '$first', not '$Expected'" }
}
function Install-Tool([string]$Archive, [string]$Exe) {
  $dir = Join-Path $dl ([IO.Path]::GetFileNameWithoutExtension($Exe))
  New-Item -ItemType Directory -Force -Path $dir | Out-Null
  Invoke-Native "$system\tar.exe" @('-xzf', $Archive, '-C', $dir)
  $file = Get-ChildItem -Path $dir -Recurse -File -Filter $Exe | Select-Object -First 1
  if (-not $file) { throw "$Exe not found in $Archive" }
  Copy-Item -Path $file.FullName -Destination "$cargoBin\$Exe" -Force
}
Write-Output '== AWS CLI @AWS_VERSION@'
Get-Pinned '@AWS_URL@' '@AWS_SHA@' "$dl\awscli.msi"
Install-Package "$system\msiexec.exe" @('/i', "$dl\awscli.msi", '/qn', '/norestart')
Write-Output '== Git for Windows @GIT_VERSION@'
Get-Pinned '@GIT_URL@' '@GIT_SHA@' "$dl\git.exe"
Install-Package "$dl\git.exe" @('/VERYSILENT', '/NORESTART', '/NOCANCEL', '/SP-', '/SUPPRESSMSGBOXES')
Write-Output '== PowerShell @PWSH_VERSION@'
Get-Pinned '@PWSH_URL@' '@PWSH_SHA@' "$dl\pwsh.msi"
Install-Package "$system\msiexec.exe" @('/i', "$dl\pwsh.msi", '/qn', '/norestart', 'ADD_PATH=1')
Write-Output '== Neovim @NVIM_VERSION@ (Scenario D)'
Get-Pinned '@NVIM_URL@' '@NVIM_SHA@' "$dl\nvim.zip"
Invoke-Native "$system\tar.exe" @('-xf', "$dl\nvim.zip", '-C', $dl)
if (-not (Test-Path -LiteralPath "$dl\nvim-win64\bin\nvim.exe" -PathType Leaf)) { throw 'the Neovim archive has no nvim-win64\bin\nvim.exe' }
# A copy, not a move: the new files take the permissions of Program Files.
Copy-Item -LiteralPath "$dl\nvim-win64" -Destination 'C:\Program Files\Neovim' -Recurse
Add-MachinePath 'C:\Program Files\Neovim\bin'
Write-Output '== Python @PYTHON_VERSION@ (Scenario E)'
Get-Pinned '@PYTHON_URL@' '@PYTHON_SHA@' "$dl\python.exe"
Install-Package "$dl\python.exe" @PYTHON_ARGS@
Write-Output '== Visual Studio Build Tools @VS_VERSION@ (MSVC x64 and ARM64, Windows SDK)'
Get-Pinned '@VS_URL@' '@VS_SHA@' "$dl\vs_buildtools.exe"
Install-Package "$dl\vs_buildtools.exe" @VS_ARGS@
Write-Output '== Rust @TOOLCHAIN@'
$env:RUSTUP_HOME = 'C:\rust\rustup'
$env:CARGO_HOME = 'C:\rust\cargo'
Get-Pinned '@RUSTUP_URL@' '@RUSTUP_SHA@' "$dl\rustup-init.exe"
Invoke-Native "$dl\rustup-init.exe" @RUSTUP_ARGS@
Write-Output '== cargo-nextest, cargo-deny, sccache'
Get-Pinned '@NEXTEST_URL@' '@NEXTEST_SHA@' "$dl\nextest.tar.gz"
Install-Tool "$dl\nextest.tar.gz" 'cargo-nextest.exe'
Get-Pinned '@DENY_URL@' '@DENY_SHA@' "$dl\deny.tar.gz"
Install-Tool "$dl\deny.tar.gz" 'cargo-deny.exe'
Get-Pinned '@SCCACHE_URL@' '@SCCACHE_SHA@' "$dl\sccache.tar.gz"
Install-Tool "$dl\sccache.tar.gz" 'sccache.exe'
Write-Output '== versions'
Invoke-Native "$cargoBin\rustc.exe" @('--version')
Invoke-Native "$cargoBin\cargo.exe" @('--version')
Invoke-Native "$cargoBin\cargo.exe" @('nextest', '--version')
Invoke-Native "$cargoBin\cargo.exe" @('deny', '--version')
Invoke-Native "$cargoBin\sccache.exe" @('--version')
Invoke-Native 'C:\Program Files\Amazon\AWSCLIV2\aws.exe' @('--version')
Invoke-Native 'C:\Program Files\Git\cmd\git.exe' @('--version')
Invoke-Native 'C:\Program Files\PowerShell\7\pwsh.exe' @('--version')
Invoke-Native 'C:\Program Files\Git\bin\bash.exe' @('--version')
Assert-Version 'C:\Program Files\Neovim\bin\nvim.exe' 'NVIM v@NVIM_VERSION@'
Assert-Version '@PYTHON_HOME@\python.exe' 'Python @PYTHON_VERSION@'
Invoke-Native "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" @('-products', '*', '-property', 'installationVersion')
Invoke-Native "$cargoBin\rustup.exe" @('target', 'list', '--installed')
Write-Output '== standard user console-runner (no administrator rights)'
if (-not (Get-LocalUser -Name 'console-runner' -ErrorAction SilentlyContinue)) {
  # A random password that is never stored or shown; every run sets a new one (see the job).
  $secret = ConvertTo-SecureString -String (New-Password) -AsPlainText -Force
  New-LocalUser -Name 'console-runner' -Password $secret -PasswordNeverExpires -AccountNeverExpires -Description 'Console builds and tests (standard user)' | Out-Null
  Remove-Variable -Name secret
}
$users = @(Get-LocalGroupMember -Group 'Users' | ForEach-Object { $_.Name })
if ($users -notcontains "$env:COMPUTERNAME\console-runner") { Add-LocalGroupMember -Group 'Users' -Member 'console-runner' }
$admins = @(Get-LocalGroupMember -Group 'Administrators' | ForEach-Object { $_.Name })
if ($admins -contains "$env:COMPUTERNAME\console-runner") { throw 'console-runner must not be an administrator' }
# C:\r holds the runs' directories; each run grants console-runner Modify on its own two only.
New-Item -ItemType Directory -Force -Path 'C:\r', 'C:\console\runs' | Out-Null
Invoke-Native "$system\icacls.exe" @('C:\r', '/inheritance:r', '/grant:r', '*S-1-5-18:(OI)(CI)F', '*S-1-5-32-544:(OI)(CI)F', '*S-1-5-32-545:(OI)(CI)RX')
Write-Output '== console-runner: Log on as a batch job (needed by tasks that run whether or not the user is logged on)'
$sid = (Get-LocalUser -Name 'console-runner').SID.Value
# secedit lists a local account by name or as *SID, depending on whether it resolves the SID.
function Test-BatchRight([string]$Line) { $Line.Contains("*$sid") -or ($Line -match '[= ,]console-runner(,|$)') }
Invoke-Native "$system\secedit.exe" @('/export', '/cfg', 'C:\console\rights.inf', '/areas', 'USER_RIGHTS') | Out-Null
$rights = @(Get-Content -Path 'C:\console\rights.inf')
if (-not (Test-BatchRight "$($rights -match '^SeBatchLogonRight ')")) {
  if ($rights -match '^SeBatchLogonRight ') {
    $rights = $rights -replace '^(SeBatchLogonRight .*)$', "`$1,*$sid"
  } else {
    $rights = $rights -replace '^\[Privilege Rights\]$', "[Privilege Rights]`r`nSeBatchLogonRight = *$sid"
  }
  Set-Content -Path 'C:\console\rights.inf' -Value $rights -Encoding Unicode
  Invoke-Native "$system\secedit.exe" @('/configure', '/db', 'C:\console\rights.sdb', '/cfg', 'C:\console\rights.inf', '/areas', 'USER_RIGHTS') | Out-Null
  Invoke-Native "$system\secedit.exe" @('/export', '/cfg', 'C:\console\rights.inf', '/areas', 'USER_RIGHTS') | Out-Null
}
$line = "$(@(Get-Content -Path 'C:\console\rights.inf') -match '^SeBatchLogonRight ')"
Write-Output $line
if (-not (Test-BatchRight $line)) { throw 'console-runner did not get the batch logon right' }
Remove-Item -Force -Path 'C:\console\rights.inf', 'C:\console\rights.sdb' -ErrorAction SilentlyContinue
Write-Output '== the toolchain: SYSTEM''s, read-only for console-runner, except the cargo caches'
# What every run executes (C:\rust\rustup, C:\rust\cargo\bin) and the cargo configuration every
# run reads (C:\rust\cargo\config.toml, made empty, and config, a hard link to it, so that
# console-runner cannot create either name; cargo sees one file under both names and does not
# warn) belong to SYSTEM and Administrators; console-runner may read them. It may add
# entries to C:\rust\cargo (cargo's registry and git caches and lock files) and change what it
# added, but has no right to replace or delete what is there. C:\.cargo, where cargo would look
# for a configuration above the working directory and a user could create one, is made the
# same way. cargo's lock files and cache index are console-runner's to make.
Remove-Item -Force -Path 'C:\rust\cargo\.package-cache', 'C:\rust\cargo\.package-cache-mutate', 'C:\rust\cargo\.global-cache' -ErrorAction SilentlyContinue
# rustup makes its proxies (cargo.exe, rustc.exe, ...) symbolic links to rustup.exe when it may
# (SYSTEM may); for other users it makes hard links. They become hard links here, so that every
# entry of the toolchain is a plain file whose own permissions the checks below see.
$proxies = @(Get-ChildItem -LiteralPath $cargoBin -Force -File | Where-Object { $_.Attributes -band [IO.FileAttributes]::ReparsePoint })
foreach ($proxy in $proxies) {
  $target = "$(@($proxy.Target)[0])"
  if (-not [IO.Path]::IsPathRooted($target)) { $target = Join-Path $cargoBin $target }
  $target = [IO.Path]::GetFullPath($target)
  if ((Split-Path -Parent $target) -ne $cargoBin -or ([IO.File]::GetAttributes($target) -band [IO.FileAttributes]::ReparsePoint)) { throw "unexpected link in ${cargoBin}: $($proxy.FullName) -> $target" }
  Remove-Item -LiteralPath $proxy.FullName -Force
  New-Item -ItemType HardLink -Path $proxy.FullName -Value $target | Out-Null
}
Write-Output ('rustup proxies made hard links: {0}' -f $proxies.Count)
if (-not (Test-Path -LiteralPath 'C:\rust\cargo\config.toml')) { [IO.File]::WriteAllText('C:\rust\cargo\config.toml', '') }
Remove-Item -Force -LiteralPath 'C:\rust\cargo\config' -ErrorAction SilentlyContinue
New-Item -ItemType HardLink -Path 'C:\rust\cargo\config' -Value 'C:\rust\cargo\config.toml' | Out-Null
New-Item -ItemType Directory -Force -Path 'C:\.cargo' | Out-Null
foreach ($dir in 'C:\rust', 'C:\.cargo') {
  Invoke-Native "$system\icacls.exe" @($dir, '/inheritance:r', '/grant:r', '*S-1-5-18:(OI)(CI)F', '*S-1-5-32-544:(OI)(CI)F', '*S-1-5-32-545:(OI)(CI)RX') | Out-Null
}
foreach ($entry in @(Get-ChildItem -LiteralPath 'C:\rust\cargo' -Force)) {
  if ($entry.PSIsContainer) { $grants = @('*S-1-5-18:(OI)(CI)F', '*S-1-5-32-544:(OI)(CI)F', '*S-1-5-32-545:(OI)(CI)RX') } else { $grants = @('*S-1-5-18:F', '*S-1-5-32-544:F', '*S-1-5-32-545:RX') }
  Invoke-Native "$system\icacls.exe" (@($entry.FullName, '/inheritance:r', '/grant:r') + $grants) | Out-Null
}
Invoke-Native "$system\icacls.exe" @('C:\rust\cargo', '/grant', 'console-runner:(WD,AD)', 'console-runner:(OI)(CI)(IO)M') | Out-Null
Write-Output '== Console at @COMMIT@: built by console-runner (cargo fetch, cargo xtask conpty, cargo xtask vt), checked and installed by SYSTEM'
$devCache = @DEV_CACHE@
New-Item -ItemType Directory -Force -Path $devCache | Out-Null
# Read-only for the builds before anything is put in it: only SYSTEM and Administrators may
# change what the runs load and link.
Invoke-Native "$system\icacls.exe" @($devCache, '/inheritance:r', '/grant:r', '*S-1-5-18:(OI)(CI)F', '*S-1-5-32-544:(OI)(CI)F', '*S-1-5-32-545:(OI)(CI)RX')
@WSL_INSTALL@
# SYSTEM's files of the build (the bundle; the build's log and status, which SYSTEM reads
# through the handles it opens now) live in a directory only SYSTEM can change. console-runner
# builds in a new directory of its own, which SYSTEM never deletes or walks: console-runner
# deletes it after the copy.
$bakeFiles = 'C:\console\bake'
$bake = 'C:\r\bake'
New-Item -ItemType Directory -Force -Path $bakeFiles | Out-Null
if (Test-Entry $bake) { throw "$bake exists before the build" }
New-Item -ItemType Directory -Path $bake | Out-Null
Invoke-Native "$system\icacls.exe" @($bake, '/setowner', 'console-runner') | Out-Null
Invoke-Native "$system\icacls.exe" @($bake, '/grant', 'console-runner:(OI)(CI)M') | Out-Null
Invoke-Native 'C:\Program Files\Amazon\AWSCLIV2\aws.exe' @('s3', 'cp', @BUNDLE_URL@, "$bakeFiles\src.bundle", '--region', @REGION@, '--only-show-errors')
$buildLog = Open-RunFile "$bakeFiles\build.log"
$buildExit = Open-RunFile "$bakeFiles\exit-code"
# The code of the repository (xtask, the dependencies' build scripts, Zig) runs as console-runner
# only.
$buildScript = @'
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$bake = 'C:\r\bake'
$files = 'C:\console\bake'
$env:RUSTUP_HOME = 'C:\rust\rustup'
$env:CARGO_HOME = 'C:\rust\cargo'
$env:CARGO_TERM_COLOR = 'never'
$env:CONSOLE_DEV_CACHE = "$bake\stage"
$env:Path = 'C:\rust\cargo\bin;C:\Program Files\Git\cmd;' + $env:Path
$log = New-Object System.IO.StreamWriter("$files\build.log", $true, (New-Object System.Text.UTF8Encoding $false))
$log.AutoFlush = $true
function Invoke-Step([string]$File, [string[]]$Arguments) {
  $ErrorActionPreference = 'Continue'
  $global:LASTEXITCODE = 1
  & $File @Arguments 2>&1 | ForEach-Object { if ($_ -is [System.Management.Automation.ErrorRecord]) { $log.WriteLine($_.Exception.Message) } else { $log.WriteLine("$_") } }
  if ($LASTEXITCODE -ne 0) { throw "$File exited with $LASTEXITCODE" }
}
$code = 1
try {
  $git = 'C:\Program Files\Git\cmd\git.exe'
  $cargo = 'C:\rust\cargo\bin\cargo.exe'
  Invoke-Step $git @('init', '-q', "$bake\src")
  Invoke-Step $git @('-C', "$bake\src", '-c', 'core.autocrlf=false', 'fetch', '-q', "$files\src.bundle", 'HEAD')
  Invoke-Step $git @('-C', "$bake\src", '-c', 'core.autocrlf=false', '-c', 'advice.detachedHead=false', 'checkout', '-q', '--detach', 'FETCH_HEAD')
  Set-Location -LiteralPath "$bake\src"
  Invoke-Step $cargo @('fetch', '--locked')
  Invoke-Step $cargo @('xtask', 'conpty')
  Invoke-Step $cargo @VT_ARGS@
  $code = 0
} catch {
  $log.WriteLine("error: $_")
} finally {
  try {
    $stream = New-Object System.IO.FileStream("$files\exit-code", 'Open', 'Write', 'ReadWrite')
    $bytes = [System.Text.Encoding]::ASCII.GetBytes("$code")
    $stream.SetLength(0)
    $stream.Write($bytes, 0, $bytes.Length)
    $stream.Dispose()
  } catch {
    $log.WriteLine("error: writing exit-code: $_")
  }
  $log.Close()
}
exit $code
'@
Set-Content -Path 'C:\console\tasks\bake-build.ps1' -Value $buildScript -Encoding UTF8
Start-RunnerTask 'console-bake-build' 'C:\console\tasks\bake-build.ps1' 100
$position = 0
$started = Get-Date
$wrote = $null
while ($true) {
  # Done once the script wrote its status and its task ended, or 30 seconds after the status (a
  # process the build left may keep the task listed as running; Stop-Runner ends it below).
  if ($buildExit.Length -gt 0 -and -not $wrote) { $wrote = Get-Date }
  $done = $wrote -and (((Get-ScheduledTask -TaskName 'console-bake-build').State -ne 'Running') -or ((Get-Date) - $wrote).TotalSeconds -gt 30)
  $bytes = Read-RunFile $buildLog $position
  $end = [Array]::LastIndexOf($bytes, [byte]10) + 1
  if ($done) { $end = $bytes.Length }
  if ($end -gt 0) {
    Write-Output ([System.Text.Encoding]::UTF8.GetString($bytes, 0, $end).TrimEnd("`r", "`n"))
    $position += $end
  }
  if ($done) { break }
  $state = (Get-ScheduledTask -TaskName 'console-bake-build').State
  if ($state -ne 'Running' -and $buildExit.Length -eq 0 -and ((Get-Date) - $started).TotalSeconds -gt 60) {
    throw ('the build as console-runner stopped without an exit code; task result 0x{0:X8}' -f (Get-ScheduledTaskInfo -TaskName 'console-bake-build').LastTaskResult)
  }
  Start-Sleep -Seconds 5
}
$buildCode = [System.Text.Encoding]::ASCII.GetString((Read-RunFile $buildExit 0)).Trim()
$buildLog.Dispose()
$buildExit.Dispose()
Unregister-ScheduledTask -TaskName 'console-bake-build' -Confirm:$false
Remove-Item -Force -Path 'C:\console\tasks\bake-build.ps1'
if ($buildCode -ne '0') { throw "the build as console-runner exited with $buildCode" }
# No process of console-runner may change what SYSTEM copies.
$left = @(Stop-Runner)
if ($left.Count -gt 0) { throw ('console-runner still has processes or tasks; what it built is not taken: ' + ($left -join ', ')) }
$stage = "$bake\stage"
function Copy-Checked([string]$From, [string]$To) {
  # A copy of what console-runner built, into SYSTEM's cache: plain files and directories only;
  # a link anywhere fails the bake.
  $attributes = [IO.File]::GetAttributes($From)
  if ($attributes -band [IO.FileAttributes]::ReparsePoint) { throw "a link in what console-runner built: $From" }
  if ($attributes -band [IO.FileAttributes]::Directory) {
    New-Item -ItemType Directory -Force -Path $To | Out-Null
    foreach ($child in @(Get-ChildItem -LiteralPath $From -Force)) { Copy-Checked $child.FullName (Join-Path $To $child.Name) }
  } else {
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $To) | Out-Null
    [IO.File]::Copy($From, $To, $true)
  }
}
function Assert-PlainDirectories([string]$Root, [string]$Relative) {
  # $Root and every directory between it and $Relative are real directories, not links, so that
  # a copy cannot be redirected (Copy-Checked checks $Relative itself and everything under it).
  $path = $Root
  $parts = @($Relative.Split('\') | Where-Object { $_ })
  for ($i = -1; $i -lt $parts.Count - 1; $i++) {
    if ($i -ge 0) { $path = Join-Path $path $parts[$i] }
    $attributes = [IO.File]::GetAttributes($path)
    if (($attributes -band [IO.FileAttributes]::ReparsePoint) -or -not ($attributes -band [IO.FileAttributes]::Directory)) { throw "not a plain directory in what console-runner built: $path" }
  }
}
function Get-Sha256([string]$File) { (Get-FileHash -Algorithm SHA256 -LiteralPath $File).Hash.ToLowerInvariant() }
# The ConPTY pair is checked against its pins (console_pty::pin) where SYSTEM keeps it.
foreach ($pinned in @CONPTY_FILES@) {
  $to = Join-Path $devCache $pinned[0]
  Assert-PlainDirectories 'C:\r' "bake\stage\$($pinned[0])"
  Copy-Checked (Join-Path $stage $pinned[0]) $to
  $hash = Get-Sha256 $to
  if ($hash -ne $pinned[1]) { throw "conpty: $to has sha256 $hash, not the pinned $($pinned[1])" }
  Write-Output "conpty: $to sha256 $hash (pinned)"
}
# Each library: only what a build uses (the static library, its headers, its stamp), with the
# stamp of the pinned inputs.
foreach ($library in @VT_LIBRARIES@) {
  $to = Join-Path $devCache $library[0]
  if (Test-Entry $to) { throw "$to exists before the copy" }
  foreach ($part in "lib\$($library[2])", 'include', 'console-vt.stamp') {
    Assert-PlainDirectories 'C:\r' "bake\stage\$($library[0])\$part"
    Copy-Checked (Join-Path (Join-Path $stage $library[0]) $part) (Join-Path $to $part)
  }
  if ((Get-Sha256 "$to\console-vt.stamp") -ne $library[1]) { throw "vt: the stamp of $to is not the stamp of the pinned inputs" }
  $lib = Join-Path $to "lib\$($library[2])"
  if (-not (Test-Path -LiteralPath $lib -PathType Leaf)) { throw "vt: $lib is missing" }
  Write-Output "vt: $to, $($library[2]) sha256 $(Get-Sha256 $lib)"
}
# console-runner deletes its build directory and empties its profile itself (rmdir deletes a
# link as a link): SYSTEM deletes nothing console-runner could write. What the profile service
# deletes afterwards is what console-runner's own logon held open (its registry hives).
$cleanupScript = @'
$ErrorActionPreference = 'Continue'
$cmd = "$env:SystemRoot\System32\cmd.exe"
& $cmd /d /c rmdir /s /q C:\r\bake 2>&1 | Out-Null
$userProfile = [Environment]::GetFolderPath('UserProfile')
foreach ($entry in @(Get-ChildItem -LiteralPath $userProfile -Force -ErrorAction SilentlyContinue)) {
  if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { & $cmd /d /c rmdir /q $entry.FullName 2>&1 | Out-Null; & $cmd /d /c del /f /q /a $entry.FullName 2>&1 | Out-Null }
  elseif ($entry.Attributes -band [IO.FileAttributes]::Directory) { & $cmd /d /c rmdir /s /q $entry.FullName 2>&1 | Out-Null }
  else { & $cmd /d /c del /f /q /a $entry.FullName 2>&1 | Out-Null }
}
$left = @(Get-ChildItem -LiteralPath $userProfile -Force -Recurse -Depth 4 -ErrorAction SilentlyContinue | ForEach-Object { $_.FullName.Substring($userProfile.Length + 1) })
[System.IO.File]::AppendAllText('C:\console\bake\profile-left.txt', ($left -join ', '))
'@
# What console-runner could not delete of its profile, reported through a run file of SYSTEM's.
$profileLeft = Open-RunFile "$bakeFiles\profile-left.txt"
Invoke-RunnerScript 'console-bake-cleanup' $cleanupScript 15
$text = [System.Text.Encoding]::UTF8.GetString((Read-RunFile $profileLeft 0))
$profileLeft.Dispose()
Write-Output "console-runner's profile after console-runner emptied it: $text"
if (Test-Entry $bake) { throw "console-runner did not delete $bake" }
Write-Output "ok: console-runner deleted $bake"
Remove-SystemDirectory $bakeFiles
Write-Output '== input methods and keyboard layouts (Spike I): part of Windows; each must be registered'
$inputMethods = @INPUT_METHODS@
foreach ($pair in $inputMethods) {
  $id = $pair[1].Split(':')[1]
  if ($id.StartsWith('{')) { $key = 'HKLM:\SOFTWARE\Microsoft\CTF\TIP\' + $id.Substring(0, 38) } else { $key = 'HKLM:\SYSTEM\CurrentControlSet\Control\Keyboard Layouts\' + $id }
  if (-not (Test-Path -LiteralPath $key)) { throw "$($pair[0]): $($pair[1]) is not registered ($key)" }
  Write-Output "ok: $($pair[0]) $($pair[1])"
}
Write-Output '== desktop builders: the display never turns off, no first-logon animation, no shutdown reason dialog'
Invoke-Native "$system\powercfg.exe" @('/change', 'monitor-timeout-ac', '0')
Set-ItemProperty -Path 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System' -Name 'EnableFirstLogonAnimation' -Value 0 -Type DWord
# The Shutdown Event Tracker would ask the logged-on user, in a modal dialog, why the builder
# restarted.
New-Item -Path 'HKLM:\SOFTWARE\Policies\Microsoft\Windows NT\Reliability' -Force | Out-Null
Set-ItemProperty -Path 'HKLM:\SOFTWARE\Policies\Microsoft\Windows NT\Reliability' -Name 'ShutdownReasonOn' -Value 0 -Type DWord
# The reports of console-runner's tasks below are run files in a directory of SYSTEM's: SYSTEM
# reads them through its handles.
$checkFiles = 'C:\console\check'
New-Item -ItemType Directory -Force -Path $checkFiles | Out-Null
$reportFile = Open-RunFile "$checkFiles\report.txt"
$reportAt = 0
function Read-Report {
  # The lines console-runner added to its report since the last read.
  $bytes = Read-RunFile $reportFile $script:reportAt
  $script:reportAt += $bytes.Length
  $lines = @([System.Text.Encoding]::UTF8.GetString($bytes) -split "`r?`n" | Where-Object { $_ })
  $lines
  return
}
Write-Output '== console-runner''s settings: the input methods, a desktop fit for GUI tests'
$settingsScript = @'
$ErrorActionPreference = 'Continue'
$system = "$env:SystemRoot\System32"
function Note([string]$Text) { [System.IO.File]::AppendAllText('C:\console\check\report.txt', "$Text`n") }
foreach ($line in @(& "$system\whoami.exe" /user /groups)) { Note "$line" }
Note "profile: $env:USERPROFILE"
# Input methods and keyboard layouts (Spike I). English (US) stays first: the display language.
$languages = New-WinUserLanguageList -Language 'en-US'
foreach ($pair in @INPUT_METHODS@) {
  $languages.Add($pair[0])
  $entry = $languages[$languages.Count - 1]
  $entry.InputMethodTips.Clear()
  $entry.InputMethodTips.Add($pair[1])
}
Set-WinUserLanguageList -LanguageList $languages -Force
# The cmdlet returns the list as one object; foreach over the variable enumerates it.
$current = Get-WinUserLanguageList
foreach ($language in $current) { Note ('language {0}: {1}' -f $language.LanguageTag, ($language.InputMethodTips -join ' ')) }
# A desktop for GUI tests: no screen saver (it would lock the session), and a window may take
# the foreground without user input.
Set-ItemProperty -Path 'HKCU:\Control Panel\Desktop' -Name 'ScreenSaveActive' -Value '0'
Set-ItemProperty -Path 'HKCU:\Control Panel\Desktop' -Name 'ForegroundLockTimeout' -Value 0 -Type DWord
# Consoles open in the classic console host, which keeps a hidden console window hidden (a
# terminal the console is handed to would show it).
$conhost = '{B23D10C0-E52E-411E-9D5B-C09FDF709C7D}'
New-Item -Path 'HKCU:\Console\%%Startup' -Force | Out-Null
Set-ItemProperty -Path 'HKCU:\Console\%%Startup' -Name 'DelegationConsole' -Value $conhost
Set-ItemProperty -Path 'HKCU:\Console\%%Startup' -Name 'DelegationTerminal' -Value $conhost
$desktop = Get-ItemProperty -Path 'HKCU:\Control Panel\Desktop'
$console = Get-ItemProperty -Path 'HKCU:\Console\%%Startup'
Note ('desktop: ScreenSaveActive {0}, ForegroundLockTimeout {1}, console host {2}' -f $desktop.ScreenSaveActive, $desktop.ForegroundLockTimeout, ($console.DelegationConsole -eq $conhost -and $console.DelegationTerminal -eq $conhost))
'@
Invoke-RunnerScript 'console-runner-settings' $settingsScript 10
$report = @(Read-Report)
$report
function Test-Report([string]$Line, [string]$Failure) {
  if (-not ($report -contains $Line)) { throw $Failure }
  Write-Output "ok: $Line"
}
if (-not ($report -match 'Medium Mandatory Level')) { throw 'console-runner does not run at Medium integrity' }
if ($report -match 'BUILTIN\\Administrators') { throw 'console-runner has administrator rights' }
# Matched by input method: Windows stores some tags shortened (pl-PL as pl, ja-JP as ja).
$methods = (@($report -match '^language ') -join ' ').ToUpperInvariant()
foreach ($pair in $inputMethods) {
  if (-not $methods.Contains($pair[1].ToUpperInvariant())) { throw "console-runner does not have the input method $($pair[1]) ($($pair[0]))" }
}
Write-Output 'ok: the input methods and keyboard layouts are in console-runner''s language list'
Test-Report 'desktop: ScreenSaveActive 0, ForegroundLockTimeout 0, console host True' 'the desktop settings of console-runner did not take'
Write-Output '== console-runner check (password task, run level Limited, like every run): what a run may not do'
# A file SYSTEM reads, as each run has two: console-runner may write to it, nothing else.
$runFile = Open-RunFile "$checkFiles\job.log"
$checkScript = @'
$ErrorActionPreference = 'Continue'
$system = "$env:SystemRoot\System32"
function Note([string]$Text) { [System.IO.File]::AppendAllText('C:\console\check\report.txt', "$Text`n") }
# What a run may do to a file SYSTEM reads: write to it, nothing else; nothing to the directory.
$runFile = 'C:\console\check\job.log'
try { [System.IO.File]::AppendAllText($runFile, "appended by console-runner`n"); Note 'run file: append allowed' } catch { Note "run file: append refused: $_" }
try { Remove-Item -LiteralPath $runFile -Force -ErrorAction Stop; Note 'run file: delete ALLOWED' } catch { Note 'run file: delete refused' }
try { Rename-Item -LiteralPath $runFile -NewName 'moved.log' -ErrorAction Stop; Note 'run file: rename ALLOWED' } catch { Note 'run file: rename refused' }
& "$system\icacls.exe" $runFile /grant 'console-runner:(F)' 2>&1 | Out-Null
if ($LASTEXITCODE -eq 0) { Note 'run file: permission change ALLOWED' } else { Note 'run file: permission change refused' }
& "$system\icacls.exe" 'C:\console\check' /grant 'console-runner:(OI)(CI)(F)' 2>&1 | Out-Null
if ($LASTEXITCODE -eq 0) { Note 'run directory: permission change ALLOWED' } else { Note 'run directory: permission change refused' }
try { [System.IO.File]::WriteAllText('C:\console\check\planted.txt', 'x'); Note 'run directory: create ALLOWED' } catch { Note 'run directory: create refused' }
# What a run may do to the toolchain: add to cargo's caches; nothing to what every run
# executes or reads.
try { [System.IO.File]::WriteAllText('C:\rust\cargo\registry\console-check.txt', 'x'); Remove-Item -LiteralPath 'C:\rust\cargo\registry\console-check.txt' -Force; Note 'toolchain: cargo cache writable' } catch { Note "toolchain: cargo cache not writable: $_" }
foreach ($target in 'C:\rust\cargo\bin\cargo.exe', 'C:\rust\cargo\config.toml', 'C:\rust\cargo\config', 'C:\rust\rustup\settings.toml', 'C:\rust\cargo\bin') {
  try { Rename-Item -LiteralPath $target -NewName 'moved' -ErrorAction Stop; Note "toolchain: rename of $target ALLOWED" } catch { Note "toolchain: rename of $target refused" }
}
foreach ($target in 'C:\rust\cargo\bin\cargo.exe', 'C:\rust\cargo\config.toml', 'C:\rust\cargo\config', 'C:\rust\rustup\settings.toml') {
  try { [System.IO.File]::AppendAllText($target, ' '); Note "toolchain: write to $target ALLOWED" } catch { Note "toolchain: write to $target refused" }
}
foreach ($target in 'C:\.cargo\config.toml', 'C:\rust\cargo\bin\cargo-console-check.exe', 'C:\rust\rustup\console-check.txt') {
  try { [System.IO.File]::WriteAllText($target, ''); Note "toolchain: create $target ALLOWED" } catch { Note "toolchain: create $target refused" }
}
# The scenario tools, found the way a shell session of the user finds them: Neovim and Python
# by name on the machine Path, Git Bash at its fixed location (where Console's bash profile
# looks for it).
$env:Path = [Environment]::GetEnvironmentVariable('Path', 'Machine')
foreach ($tool in @(@('nvim', 'nvim'), @('python', 'python'), @('bash', 'C:\Program Files\Git\bin\bash.exe'))) {
  try {
    $lines = @(& $tool[1] --version 2>&1 | ForEach-Object { "$_".Trim() } | Where-Object { $_ })
    $found = Get-Command $tool[1] -CommandType Application | Select-Object -First 1
    Note "tool $($tool[0]): $($lines[0])"
    Note "tool $($tool[0]) at: $($found.Source)"
  } catch { Note "tool $($tool[0]): failed: $_" }
}
# For the log only: what the logon gave this task.
Note "logon environment: USERPROFILE=$env:USERPROFILE APPDATA=$env:APPDATA LOCALAPPDATA=$env:LOCALAPPDATA USERDOMAIN=$env:USERDOMAIN"
'@
Invoke-RunnerScript 'console-run-check' $checkScript 10
$report = @(Read-Report)
$report
Test-Report 'run file: append allowed' 'console-runner cannot write a run file'
Test-Report 'run file: delete refused' 'console-runner can delete a run file'
Test-Report 'run file: rename refused' 'console-runner can rename a run file'
Test-Report 'run file: permission change refused' 'console-runner can change the permissions of a run file'
Test-Report 'run directory: permission change refused' 'console-runner can change the permissions of the directory of the run files'
Test-Report 'run directory: create refused' 'console-runner can create a file next to the run files'
Test-Report 'toolchain: cargo cache writable' 'console-runner cannot write the cargo cache'
if ($report -match '^toolchain: .* ALLOWED$') { throw ('console-runner can change the toolchain: ' + (@($report -match '^toolchain: .* ALLOWED$') -join '; ')) }
Write-Output ('ok: console-runner can neither rename, write, nor add to what runs execute and read ({0} attempts refused)' -f @($report -match '^toolchain: .* refused$').Count)
Test-Report 'tool nvim: NVIM v@NVIM_VERSION@' 'console-runner does not find Neovim @NVIM_VERSION@ by name'
Test-Report 'tool python: Python @PYTHON_VERSION@' 'console-runner does not find Python @PYTHON_VERSION@ by name'
if (-not ($report -like 'tool bash: GNU bash, version *')) { throw 'console-runner cannot run Git Bash' }
Write-Output "ok: $(@($report -like 'tool bash: *')[0])"
$text = [System.Text.Encoding]::UTF8.GetString((Read-RunFile $runFile 0))
$runFile.Dispose()
$reportFile.Dispose()
if (-not $text.Contains('appended by console-runner')) { throw 'SYSTEM does not read what console-runner wrote to its run file' }
Write-Output 'ok: SYSTEM reads the run file through its handle'
$left = @(Stop-Runner)
if ($left.Count -gt 0) { throw ('console-runner still has: ' + ($left -join ', ')) }
Remove-SystemDirectory $checkFiles
Write-Output '== nothing SYSTEM runs, reads, or finds by name, no pinned library, and nothing of the toolchain is owned or writable by console-runner'
# The SIDs in console-runner's tokens (batch logon and desktop session): the user and its groups.
$tokenSids = @($sid, 'S-1-1-0', 'S-1-5-32-545', 'S-1-5-3', 'S-1-5-4', 'S-1-5-11', 'S-1-5-15', 'S-1-5-113', 'S-1-5-64-10', 'S-1-2-0', 'S-1-2-1')
# Create files, create folders, delete children, delete, change permissions, take ownership,
# generic write, generic all.
$writeMask = 0x2 -bor 0x4 -bor 0x40 -bor 0x10000 -bor 0x40000 -bor 0x80000 -bor 0x40000000 -bor 0x10000000
function Test-Writable([string]$Path) {
  # A missing directory is as dangerous as a writable one if the user could create it.
  $probe = $Path
  while (-not (Test-Path -LiteralPath $probe)) { $probe = Split-Path -Parent $probe; if (-not $probe) { return $true } }
  $acl = Get-Acl -LiteralPath $probe
  # The owner can always change the permissions, whatever the access list says.
  if ($tokenSids -contains $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value) { return $true }
  foreach ($rule in $acl.Access) {
    if ($rule.AccessControlType -ne 'Allow') { continue }
    if ($rule.PropagationFlags -band [Security.AccessControl.PropagationFlags]::InheritOnly) { continue }
    try { $ruleSid = $rule.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value } catch { continue }
    if (($tokenSids -contains $ruleSid) -and (([int64]$rule.FileSystemRights) -band $writeMask)) { return $true }
  }
  return $false
}
function Find-Writable([string]$Root) {
  # Every entry under $Root, recursively, that console-runner owns or may change; a link (never
  # entered) counts too.
  $found = @()
  $queue = New-Object 'System.Collections.Generic.Queue[string]'
  $queue.Enqueue($Root)
  while ($queue.Count -gt 0) {
    $item = $queue.Dequeue()
    $attributes = [IO.File]::GetAttributes($item)
    if ($attributes -band [IO.FileAttributes]::ReparsePoint) { $found += "$item (a link)"; continue }
    if (Test-Writable $item) { $found += $item }
    if ($attributes -band [IO.FileAttributes]::Directory) {
      foreach ($child in @(Get-ChildItem -LiteralPath $item -Force)) { $queue.Enqueue($child.FullName) }
    }
  }
  return $found
}
# Positive controls: console-runner's cargo cache is meant to be writable by it, and a directory
# it owns (with no more than read access) is unsafe too; the checks must say so for both. (The
# control directory is SYSTEM's own and empty; no process of console-runner has seen it.)
$cargoCache = 'C:\rust\cargo\registry'
if (-not (Test-Writable $cargoCache)) { throw "the writability check does not detect console-runner's access to $cargoCache" }
if (@(Find-Writable $cargoCache).Count -eq 0) { throw "the recursive check does not detect console-runner's access to $cargoCache" }
Write-Output "control: $cargoCache (console-runner's cargo cache, as intended) is detected"
$owned = 'C:\console\owned'
New-Item -ItemType Directory -Force -Path $owned | Out-Null
Invoke-Native "$system\icacls.exe" @($owned, '/setowner', 'console-runner') | Out-Null
$detected = Test-Writable $owned
[System.IO.Directory]::Delete($owned)
if (-not $detected) { throw "the writability check does not detect a directory owned by console-runner" }
Write-Output 'control: a directory owned by console-runner (read access only) is detected'
$unsafe = @()
$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine') -split ';' | Where-Object { $_.Trim() }
foreach ($entry in @($machinePath) + @('C:\console', 'C:\console\tasks', 'C:\console\active', 'C:\console\runs', 'C:\r', 'C:\rust')) {
  $dir = [Environment]::ExpandEnvironmentVariables($entry.Trim()).TrimEnd('\')
  if (Test-Writable $dir) { $unsafe += $dir; Write-Output "unsafe: $dir" } else { Write-Output "ok: $dir" }
}
foreach ($root in @($devCache, 'C:\rust\rustup', $cargoBin, 'C:\rust\cargo\config', 'C:\rust\cargo\config.toml', 'C:\.cargo')) {
  $found = @(Find-Writable $root)
  if ($found.Count -gt 0) { $unsafe += $found; $found | ForEach-Object { Write-Output "unsafe: $_" } } else { Write-Output "ok: everything in $root" }
}
if (($machinePath | ForEach-Object { $_.Trim().TrimEnd('\') }) -contains $cargoBin) { $unsafe += "$cargoBin on the machine Path" }
if ($unsafe.Count -gt 0) { throw ('owned or writable by console-runner or its groups: ' + ($unsafe -join ', ')) }
Write-Output '== hydration at boot: the files runs start first, read once in the background (task console-hydrate, SYSTEM)'
# SYSTEM reads only trees console-runner cannot write: each one is checked, entry by entry, and
# one console-runner could write is left out (with the reason in this log).
$hydrateTrees = @()
foreach ($tree in @HYDRATE_TREES@) {
  $path = [Environment]::ExpandEnvironmentVariables($tree)
  if (-not (Test-Path -LiteralPath $path)) { Write-Output "not hydrated: $path does not exist"; continue }
  $found = @(Find-Writable $path)
  if ($found.Count -gt 0) { Write-Output ("not hydrated: console-runner can write in {0}: {1}" -f $path, (@($found | Select-Object -First 3) -join ', ')); continue }
  $hydrateTrees += $tree
  Write-Output "hydrated at boot: $path"
}
$hydrateBody = @'
@HYDRATE@
'@
$treeList = '$trees = @(' + (@($hydrateTrees | ForEach-Object { "'" + $_.Replace("'", "''") + "'" }) -join ', ') + ')'
Set-Content -LiteralPath 'C:\console\hydrate.ps1' -Value ($treeList + "`r`n" + $hydrateBody) -Encoding UTF8
$action = New-ScheduledTaskAction -Execute $powershell -Argument '-NoProfile -NonInteractive -File C:\console\hydrate.ps1'
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes 60) -MultipleInstances IgnoreNew -Priority 7
Register-ScheduledTask -TaskName 'console-hydrate' -Action $action -Trigger (New-ScheduledTaskTrigger -AtStartup) -Settings $settings -User 'SYSTEM' -RunLevel Highest -Force | Out-Null
# Once now, as a check: the files are local on this instance, so it is quick.
Remove-Item -LiteralPath 'C:\console\hydrate.log' -ErrorAction SilentlyContinue
Start-ScheduledTask -TaskName 'console-hydrate'
$deadline = (Get-Date).AddMinutes(20)
do {
  Start-Sleep -Seconds 5
  $hydrateLog = @(Get-Content -LiteralPath 'C:\console\hydrate.log' -ErrorAction SilentlyContinue)
} until (($hydrateLog -match '^done: ') -or (Get-Date) -gt $deadline)
$hydrateLog
if (-not ($hydrateLog -match '^done: ')) { throw ('the hydration task did not finish; task result 0x{0:X8}' -f (Get-ScheduledTaskInfo -TaskName 'console-hydrate').LastTaskResult) }
if ($hydrateLog -match '^error: ') { throw 'the hydration task reported an error' }
Remove-Item -LiteralPath 'C:\console\hydrate.log'
Write-Output '== console-runner: no process and no scheduled task in the image'
$left = @(Stop-Runner)
if ($left.Count -gt 0) { throw ('console-runner still has: ' + ($left -join ', ')) }
$runnerTasks = @(Get-ScheduledTask -ErrorAction SilentlyContinue | Where-Object { ($_.Principal.UserId -match '(^|\\)console-runner$') -or ($_.Principal.UserId -eq $sid) })
if ($runnerTasks.Count -gt 0) { throw ('console-runner has scheduled tasks: ' + (($runnerTasks | ForEach-Object { $_.TaskPath + $_.TaskName }) -join ', ')) }
Write-Output 'ok: console-runner has no process and no scheduled task'
@FINISH@"##;

#[cfg(test)]
mod tests {
    use super::*;

    fn toolchain() -> Toolchain {
        Toolchain::parse(
            "[toolchain]\nchannel = \"1.97.1\"\nprofile = \"minimal\"\n\
             components = [\"rustfmt\", \"clippy\"]\n\
             targets = [\"x86_64-unknown-linux-gnu\", \"aarch64-apple-darwin\"]\n",
        )
        .unwrap()
    }

    fn no_placeholder_left(script: &str) {
        let bytes = script.as_bytes();
        for (i, _) in script.match_indices('@') {
            let name: String = script[i + 1..]
                .chars()
                .take_while(|c| c.is_ascii_uppercase() || *c == '_')
                .collect();
            let closes = bytes.get(i + 1 + name.len()) == Some(&b'@');
            assert!(name.is_empty() || !closes, "placeholder @{name}@ left in:\n{script}");
        }
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn source() -> Source<'static> {
        Source {
            bucket: "bucket-1",
            region: "eu-north-1",
            bundle: "bundles/bake-1.bundle",
            commit: "abc1234",
        }
    }

    fn desktop_job() -> String {
        job(&Job {
            os: Os::Windows,
            run_id: "r3",
            bucket: "b",
            region: "eu-north-1",
            program: Program::Cargo,
            cargo_args: &args(&["run", "-p", "console-ui", "--example", "grid_demo"]),
            prepare: &[],
            as_system: false,
            desktop: Some(Desktop::Windows),
            user_manager: false,
            wsl: false,
            timeout_minutes: 60,
            scratch_gib: None,
        })
    }

    #[test]
    fn a_desktop_builder_logs_its_user_on_with_a_password_only_lsa_holds() {
        let plain = user_data(Os::Windows, false, None);
        let desktop = user_data(Os::Windows, true, None);
        no_placeholder_left(&desktop);
        // The guard comes first and is the same; the desktop part follows it.
        assert!(desktop.starts_with(plain.strip_suffix("</powershell>\n").unwrap()));
        assert!(desktop.ends_with("}\n</powershell>\n"));
        assert!(!plain.contains("AutoAdminLogon") && !plain.contains("LsaStorePrivateData"));
        // Generated on the instance, set on the account, stored as the LSA secret only.
        assert!(desktop.contains("$password = New-Password\n"));
        assert!(desktop.contains("[ConsoleAutoLogon]::StoreSecret('DefaultPassword', $password)"));
        assert!(desktop.contains("LsaStorePrivateData(policy, ref key, ref data)"));
        assert!(desktop.contains("Marshal.ZeroFreeGlobalAllocUnicode(data.Buffer)"));
        assert!(desktop.contains(
            "Remove-ItemProperty -Path $winlogon -Name 'DefaultPassword' -ErrorAction SilentlyContinue"
        ));
        assert!(desktop.contains("-Name 'AutoAdminLogon' -Value '1'"));
        assert!(desktop.contains("-Name 'ForceAutoLogon' -Value '1'"));
        assert!(desktop.contains("-Name 'DefaultUserName' -Value 'console-runner'"));
        // The password goes nowhere else: these are the only lines that use it.
        let uses: Vec<&str> =
            desktop.lines().map(str::trim).filter(|l| l.contains("$password")).collect();
        assert_eq!(
            uses,
            [
                "$password = New-Password",
                "Set-LocalUser -Name 'console-runner' -Password (ConvertTo-SecureString -String $password -AsPlainText -Force)",
                "[ConsoleAutoLogon]::StoreSecret('DefaultPassword', $password)",
            ]
        );
        assert!(desktop.contains("Remove-Variable -Name password\n"));
        // Once per instance, then one restart, by full path; a failure is kept for the probe.
        assert!(desktop.contains("if (-not (Test-Path -LiteralPath 'C:\\console\\desktop')) {"));
        let abort = desktop.find("& \"$system\\shutdown.exe\" /a 2>&1 | Out-Null }").unwrap();
        assert!(abort < desktop.find("& \"$system\\shutdown.exe\" /r /t 5").unwrap());
        assert!(desktop.contains("Set-Content -Path 'C:\\console\\desktop-failed' -Value \"$_\""));
        // Linux has no desktop builders.
        assert_eq!(user_data(Os::LinuxArm64, true, None), user_data(Os::LinuxArm64, false, None));
    }

    #[test]
    fn a_desktop_job_runs_an_interactive_task_without_a_password_and_takes_screenshots() {
        let script = desktop_job();
        no_placeholder_left(&script);
        assert!(script.contains("$desktop = $true\n"));
        let branch = script.split("    if ($desktop) {\n").nth(1).unwrap();
        let branch = branch.split("    } else {\n").next().unwrap();
        assert!(branch.contains("$session = Find-DesktopSession"));
        assert!(
            branch
                .contains("throw 'console-runner is not logged on to the desktop of this builder'")
        );
        assert!(branch.contains(
            "New-ScheduledTaskPrincipal -UserId 'console-runner' -LogonType Interactive -RunLevel Limited"
        ));
        assert!(branch.contains("-Principal $principal -Force"));
        assert!(branch.contains(
            "-Argument \"-NoProfile -NonInteractive -WindowStyle Hidden -File $taskScript\""
        ));
        assert!(!branch.contains("Password") && !branch.contains("Set-LocalUser"));
        // The user is logged off before and after the run (Winlogon logs it on again into a
        // fresh session); every older process of the user is killed, the fresh session kept.
        let reset = script.split("function Reset-Desktop {").nth(1).unwrap();
        let reset = reset.split("\n}\n").next().unwrap();
        assert!(reset.contains(
            "foreach ($id in $sessions) { & \"$system\\logoff.exe\" $id 2>&1 | Out-Null }"
        ));
        assert!(reset.contains("$session = Find-DesktopSession $since"));
        assert!(
            reset.contains("if ($old.Count -eq 0 -and $session) { return @($session, $since) }")
        );
        assert!(reset.contains("throw 'console-runner was not logged on again after the logoff'"));
        assert!(script.contains(
            "    $fresh = Reset-Desktop\n    $left = @(Stop-Runner $fresh[0] $fresh[1])\n"
        ));
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(body.contains("$desktop = $true\n"));
        assert!(body.contains(&format!(
            ".AddArgument(\"$results\\screenshots\").AddArgument({SCREENSHOT_EVERY_SECS}).AddArgument({SCREENSHOT_MAX})"
        )));
        assert!(
            body.contains("$graphics.CopyFromScreen($area.Left, $area.Top, 0, 0, $bitmap.Size)")
        );
        assert!(body.contains("if ($hash -ne $last) {"));
        assert!(body.contains("$screens.Stop()"));
        assert!(!body.lines().any(|line| line.starts_with("'@")));
    }

    #[test]
    fn the_desktop_probe_reports_ready_not_yet_and_failed() {
        let probe = desktop_probe();
        no_placeholder_left(&probe);
        assert!(
            probe.contains(
                "function Find-DesktopSession([datetime]$Since = [datetime]::MinValue) {"
            )
        );
        assert!(probe.contains("$_.SessionId -gt 0 -and $_.UserName -like '*\\console-runner'"));
        assert!(probe.contains("exit 0 }"));
        assert!(probe.contains("exit 1\n"));
        assert!(probe.contains("exit 2\n"));
        assert!(probe.contains(&format!("AddSeconds({DESKTOP_PROBE_WAIT_SECS})")));
    }

    #[test]
    fn jobs_point_the_build_at_the_image_libraries_and_direct_runs_require_detachment() {
        let linux = linux_job(false);
        assert!(linux.contains("\n  CONSOLE_DEV_CACHE=/opt/console-dev )\n"));
        let direct = direct_job(Os::LinuxArm64, &["nextest", "run"], &[]);
        assert!(
            direct
                .contains("\n  CONSOLE_DEV_CACHE=/opt/console-dev CONSOLE_REQUIRE_DETACHMENT=1)\n")
        );
        let windows = direct_job(Os::Windows, &["nextest", "run"], &[]);
        assert!(windows.contains("if ($true) { $env:CONSOLE_REQUIRE_DETACHMENT = '1' }"));
    }

    #[test]
    fn quoting_survives_every_special_character() {
        assert_eq!(sh_quote("plain"), "'plain'");
        assert_eq!(sh_quote("it's $HOME `x`"), r"'it'\''s $HOME `x`'");
        assert_eq!(ps_quote("it's $env:X"), "'it''s $env:X'");
        assert_eq!(ps_quote("a\u{2019}b"), "'a\u{2019}\u{2019}b'");
        assert_eq!(ps_array(&args(&["a", "b'c"])), "@('a', 'b''c')");
    }

    #[test]
    fn arguments_that_cannot_travel_are_rejected() {
        assert!(check_args(Os::LinuxArm64, &[]).is_err());
        assert!(check_args(Os::LinuxArm64, &args(&["nextest", "run"])).is_ok());
        assert!(check_args(Os::LinuxArm64, &args(&["a\nb"])).is_err());
        assert!(check_args(Os::Windows, &args(&["a\rb"])).is_err());
        assert!(check_args(Os::LinuxArm64, &args(&["-E", "test(\"x\")"])).is_ok());
        assert!(check_args(Os::Windows, &args(&["-E", "test(\"x\")"])).is_err());
        assert!(check_args(Os::Windows, &args(&["-E", "test(x) & !test(y)"])).is_ok());
    }

    #[test]
    fn the_toolchain_file_is_read_and_targets_follow_the_os() {
        let t = toolchain();
        assert_eq!(t.channel, "1.97.1");
        assert_eq!(t.components, ["rustfmt", "clippy"]);
        assert_eq!(
            t.targets_for(Os::LinuxArm64),
            [
                "x86_64-unknown-linux-gnu",
                "aarch64-unknown-linux-musl",
                "x86_64-unknown-linux-musl",
                "aarch64-apple-darwin"
            ]
        );
        assert_eq!(
            t.targets_for(Os::LinuxX64),
            [
                "aarch64-unknown-linux-gnu",
                "x86_64-unknown-linux-musl",
                "aarch64-unknown-linux-musl",
                "aarch64-apple-darwin"
            ]
        );
        assert_eq!(
            t.targets_for(Os::Windows),
            [
                "aarch64-pc-windows-msvc",
                "x86_64-unknown-linux-musl",
                "aarch64-unknown-linux-musl",
                "x86_64-unknown-linux-gnu",
                "aarch64-apple-darwin"
            ]
        );
        assert!(Toolchain::parse("[toolchain]\nchannel = \"1.97; rm -rf /\"").is_err());
        assert!(Toolchain::parse("[other]").is_err());
    }

    #[test]
    fn user_data_installs_a_guard_that_survives_reboots_and_holds_no_instance_value() {
        let linux = user_data(Os::LinuxArm64, false, None);
        assert!(linux.starts_with("#!/bin/bash\n"));
        assert!(linux.contains("systemctl enable --now console-guard.timer"));
        assert!(linux.contains("/etc/systemd/system/console-guard.timer"));
        assert!(linux.contains("latest/meta-data/tags/instance/ExpiresAt"));
        assert!(linux.contains("deadline=$(( boot + 180 * 60 ))"));
        assert!(linux.contains("-ge 1200 ]"));
        assert!(linux.contains("find /var/console/active -type f -mmin -165"));
        // The backstop: the system's own timer for the same deadline, set once at first boot.
        assert!(linux.contains("  shutdown -P \"+$minutes\" 'console builder: lifetime backstop'"));
        assert!(linux.contains("\n/usr/local/sbin/console-guard backstop || echo"));
        let backstop = linux.find("if [ \"${1:-}\" = backstop ]; then").unwrap();
        assert!(linux.find("if [ \"$tagged\" -lt \"$deadline\" ]").unwrap() < backstop);
        assert!(
            backstop < linux.find("shutdown -h now 'console builder: lifetime reached'").unwrap()
        );
        no_placeholder_left(&linux);

        let windows = user_data(Os::Windows, false, None);
        assert!(windows.starts_with("<powershell>\n") && windows.ends_with("</powershell>\n"));
        assert!(windows.contains("$startup = New-ScheduledTaskTrigger -AtStartup"));
        assert!(windows.contains("$startup.Repetition = $every.Repetition"));
        assert!(!windows.contains("RepetitionDuration"), "the repetition has no end");
        assert!(windows.contains("-Trigger @($every, $startup)"));
        assert!(windows.contains("latest/meta-data/tags/instance/ExpiresAt"));
        assert!(windows.contains("$deadline = $boot.AddMinutes(180)"));
        assert!(windows.contains("-ge 1200)"));
        assert!(windows.contains("$now.AddMinutes(-165)"));
        // The backstop, set at every start of the guard and once by the user data itself; the
        // guard's own shutdown cancels it first (Windows refuses a second pending shutdown).
        assert!(windows.contains(
            "if ($left -gt 60) { & $shutdown /s /f /t $left /c 'console builder: lifetime backstop' 2>&1 | Out-Null }"
        ));
        assert!(
            windows.contains(
                "  & $shutdown /a 2>&1 | Out-Null\n  & $shutdown /s /f /t 0 /c $Reason\n"
            )
        );
        assert!(windows.contains(
            "if ($now -ge $deadline) { Stop-Builder 'console builder: lifetime reached' }"
        ));
        assert!(
            windows.contains(
                "& $powershell -NoProfile -NonInteractive -File 'C:\\console\\guard.ps1'"
            )
        );
        no_placeholder_left(&windows);

        // Nothing depends on the launch, so an image baked from a builder carries a correct guard.
        assert_eq!(user_data(Os::LinuxArm64, false, None), linux);
        assert!(!linux.contains("2026") && !windows.contains("2026"));
    }

    #[test]
    fn the_guard_deadline_is_the_earlier_of_the_tag_and_boot_plus_the_maximum_lifetime() {
        let linux = user_data(Os::LinuxArm64, false, None);
        assert!(linux.contains("deadline=$(( boot + 180 * 60 ))"));
        assert!(linux.contains("if [ \"$tagged\" -lt \"$deadline\" ]; then deadline=$tagged; fi"));
        let windows = user_data(Os::Windows, false, None);
        assert!(windows.contains("$deadline = $boot.AddMinutes(180)"));
        assert!(windows.contains("if ($tagged -lt $deadline) { $deadline = $tagged }"));
    }

    #[test]
    fn the_guard_uses_system_programs_by_full_path_or_a_fixed_path() {
        let linux = user_data(Os::LinuxArm64, false, None);
        assert_eq!(linux.matches(&format!("export PATH={LINUX_ROOT_PATH}\n")).count(), 2);
        assert!(!linux.contains("/opt/cargo"));
        let windows = user_data(Os::Windows, false, None);
        assert!(windows.contains("$shutdown = \"$env:SystemRoot\\System32\\shutdown.exe\""));
        assert!(
            windows.contains("$powershell = \"$system\\WindowsPowerShell\\v1.0\\powershell.exe\"")
        );
        assert!(
            windows.contains("-Execute $powershell -Argument '-NoProfile -NonInteractive -File")
        );
        assert!(windows.contains("& \"$system\\icacls.exe\" 'C:\\console' /inheritance:r"));
        assert!(!windows.contains("& shutdown.exe") && !windows.contains("'powershell.exe'"));
        // The guard is registered even if the lock-down fails.
        let icacls = windows.find("icacls.exe\" 'C:\\console'").unwrap();
        assert!(windows[icacls..].contains("Register-ScheduledTask -TaskName 'console-guard'"));
        assert!(!windows.contains("throw"));
    }

    /// Arguments that would break or inject into a shell or PowerShell if quoted carelessly.
    const NASTY: &[&str] = &[
        "nextest",
        "run",
        "-E",
        "test(it's)",
        "with space",
        "$(touch /tmp/console-injected)",
        "`touch /tmp/console-injected`",
        "$HOME ${PATH} $env:Path",
        "a\"b",
        "'",
        "''",
        "--config",
        "build.rustflags=[\"-Dwarnings\"]",
        "back\\slash;semi|pipe&amp>redir",
        "x\u{2019}y\u{2018}z",
    ];

    fn linux_job_with(cargo: &[&str], as_system: bool) -> String {
        job(&Job {
            os: Os::LinuxArm64,
            run_id: "20261115-190405-ab12",
            bucket: "console-build-1-eu-north-1",
            region: "eu-north-1",
            program: Program::Cargo,
            cargo_args: &args(cargo),
            prepare: &[],
            as_system,
            desktop: None,
            user_manager: false,
            wsl: false,
            timeout_minutes: 60,
            scratch_gib: None,
        })
    }

    fn linux_job(as_system: bool) -> String {
        linux_job_with(&["nextest", "run", "-E", "test(it's)"], as_system)
    }

    fn windows_job(as_system: bool, cargo: &[&str]) -> String {
        job(&Job {
            os: Os::Windows,
            run_id: "r1",
            bucket: "b",
            region: "eu-north-1",
            program: Program::Cargo,
            cargo_args: &args(cargo),
            prepare: &[],
            as_system,
            desktop: None,
            user_manager: false,
            wsl: false,
            timeout_minutes: 45,
            scratch_gib: None,
        })
    }

    /// The job of a run with a scratch volume of 20 GiB.
    fn scratch_job(os: Os, as_system: bool) -> String {
        job(&Job {
            os,
            run_id: "20261121-120000-ab12",
            bucket: "b",
            region: "eu-north-1",
            program: Program::Nextest,
            cargo_args: &args(&["nextest", "run", "-p", "console-benchmarks"]),
            prepare: &[],
            as_system,
            desktop: None,
            user_manager: false,
            wsl: false,
            timeout_minutes: 60,
            scratch_gib: Some(20),
        })
    }

    /// `--scratch-volume` (see "Scratch volume"): root or SYSTEM finds the empty disk of exactly
    /// the size asked for, formats and mounts it, and gives the run's new directory on it to the
    /// user while it is empty; the command finds it in `CONSOLE_SCRATCH_DIR`. Without the option
    /// the job has none of it.
    #[test]
    fn a_scratch_volume_is_formatted_mounted_and_named_to_the_command() {
        let linux = scratch_job(Os::LinuxArm64, false);
        no_placeholder_left(&linux);
        let bytes = (20u64 << 30).to_string();
        assert!(
            linux.contains(&format!("[ \"$(lsblk -dnbo SIZE \"$disk\" | tr -d ' ')\" = {bytes} ]"))
        );
        assert!(linux.contains("! blkid -p \"$disk\""), "only a disk without a file system");
        assert!(linux.contains("lazy_itable_init=0,lazy_journal_init=0"));
        assert!(linux.contains("mount -o noatime \"$scratch_dev\" '/mnt/console-scratch' || exit"));
        assert!(linux.contains("scratch='/mnt/console-scratch/20261121-120000-ab12'\n"));
        assert!(linux.contains("chown runner:runner \"$scratch\""));
        assert!(linux.contains("build_env+=(\"CONSOLE_SCRATCH_DIR=$scratch\")"));
        // Before the command, after the checkout, in root's part.
        let at = |needle: &str| linux.find(needle).unwrap();
        assert!(at("== scratch volume") > at("bash -c \"$junit\""));
        assert!(at("== scratch volume") < at("cd \"$work\" || exit"));

        let windows = scratch_job(Os::Windows, false);
        no_placeholder_left(&windows);
        assert!(windows.contains(&format!(
            "-not $_.IsBoot -and -not $_.IsSystem -and $_.Size -eq {bytes} }})"
        )));
        assert!(windows.contains("Initialize-Disk -Number $scratchDisk -PartitionStyle GPT"));
        assert!(windows.contains("-UseMaximumSize -DriveLetter S\n"));
        assert!(windows.contains("$scratchDir = 'S:\\20261121-120000-ab12'\n"));
        assert!(
            windows.contains("& \"$system\\icacls.exe\" $scratchDir /setowner 'console-runner'")
        );
        assert!(windows.contains("$env:CONSOLE_SCRATCH_DIR = 'S:\\20261121-120000-ab12'\n"));
        // SYSTEM prepares it before the user's task exists.
        let at = |needle: &str| windows.find(needle).unwrap();
        assert!(at("== scratch volume") > at("New-Item -ItemType Directory -Path $runDir"));
        assert!(at("== scratch volume") < at("Register-ScheduledTask"));

        for plain in [linux_job(false), windows_job(false, &["check"])] {
            assert!(!plain.contains("== scratch volume"), "no scratch volume without the option");
            assert!(!plain.contains("CONSOLE_SCRATCH_DIR"));
        }
    }

    /// The job of a run with the given desktop, user manager, and WSL options.
    fn session_job(os: Os, desktop: Option<Desktop>, user_manager: bool, wsl: bool) -> String {
        job(&Job {
            os,
            run_id: "20261122-090000-cd34",
            bucket: "b",
            region: "eu-north-1",
            program: Program::Cargo,
            cargo_args: &args(&["test", "-p", "console", "--test", "linux_smoke"]),
            prepare: &[],
            as_system: false,
            desktop,
            user_manager,
            wsl,
            timeout_minutes: 30,
            scratch_gib: None,
        })
    }

    #[test]
    fn a_linux_desktop_run_starts_its_display_as_the_user_and_runs_the_command_in_it() {
        let plain = linux_job(false);
        for absent in ["Xvfb", "dbus-run-session", "enable-linger", "CONSOLE_DESKTOP_EOF"] {
            assert!(!plain.contains(absent), "{absent}");
        }
        assert!(plain.contains("timeout -k 60 \"$(left)\" \"${session[@]}\" /opt/cargo/bin/cargo"));
        assert!(plain.contains("\nsession=()\n"));
        let x11 = session_job(Os::LinuxArm64, Some(Desktop::X11), false, false);
        no_placeholder_left(&x11);
        // Root makes only the empty screenshot directory and gives it to runner.
        let root = x11.split("desktop=$(cat <<'CONSOLE_DESKTOP_EOF'").next().unwrap();
        assert!(root.contains("shots=\"$runs/$run.screenshots\"\nmkdir -m 0700 \"$shots\" || exit\nchown runner:runner \"$shots\" || exit\n"));
        // The session runs as runner (the command's own prefix), in a D-Bus session of its own.
        assert!(x11.contains(
            "  session=(dbus-run-session -- bash -c \"$desktop\" desktop \"$shots\" x11)\n"
        ));
        assert!(x11.contains(
            "\"${as_user[@]}\" \"${build_env[@]}\" timeout -k 60 \"$(left)\" \"${session[@]}\""
        ));
        let session = x11
            .split("<<'CONSOLE_DESKTOP_EOF'\n")
            .nth(1)
            .unwrap()
            .split("\nCONSOLE_DESKTOP_EOF\n")
            .next()
            .unwrap();
        assert!(session.contains("Xvfb :99 -screen 0 1920x1080x24 -nolisten tcp -noreset"));
        assert!(session.contains("export DISPLAY=:99"));
        assert!(
            session.contains("export CONSOLE_DESKTOP=\"$mode\" CONSOLE_SCREENSHOTS=\"$shots\"")
        );
        assert!(session.contains("ls /usr/share/vulkan/icd.d/lvp_icd*.json"));
        assert!(session.contains("export VK_ICD_FILENAMES=\"$lavapipe\""));
        assert!(session.contains("string:org.a11y.Status string:IsEnabled variant:boolean:true"));
        assert!(session.contains("shoot() { import -window root \"png:$1\"; }"));
        assert!(session.contains("shoot() { grim \"$1\"; }"));
        assert!(session.contains("WLR_BACKENDS=headless WLR_RENDERER=pixman"));
        assert!(session.contains("xwayland disable"));
        assert!(session.contains(&format!("while [ \"$count\" -lt {SCREENSHOT_MAX} ]; do")));
        assert!(session.contains(&format!("sleep {SCREENSHOT_EVERY_SECS}\n")));
        assert!(session.contains("\"$@\"\nstatus=$?\n"));
        assert!(session.ends_with("exit \"$status\""));
        // The user's collection uploads the screenshots (root never reads them).
        assert!(x11.contains(
            "bash -c \"$collect\" collect \"$work\" \"s3://$bucket/results/$run/\" \"$shots\""
        ));
        assert!(x11.contains("cp -R -P \"$3\" \"$stage/screenshots\""));
        let sway = session_job(Os::LinuxX64, Some(Desktop::Sway), false, false);
        assert!(sway.contains(
            "  session=(dbus-run-session -- bash -c \"$desktop\" desktop \"$shots\" sway)\n"
        ));
    }

    #[test]
    fn a_user_manager_lingers_for_the_run_and_ends_with_it() {
        let job = session_job(Os::LinuxArm64, None, true, false);
        no_placeholder_left(&job);
        assert!(job.contains("loginctl enable-linger runner || exit\n"));
        assert!(job.contains("systemctl is-active --quiet \"user@$user_manager.service\""));
        assert!(job.contains("build_env+=(\"XDG_RUNTIME_DIR=/run/user/$user_manager\" \"DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$user_manager/bus\")"));
        // Ended before the hygiene that kills runner's processes.
        let finish = job.split("finish() {").nth(1).unwrap();
        let ended = finish.find("loginctl terminate-user runner").unwrap();
        assert!(finish.find("loginctl disable-linger runner").unwrap() < ended);
        assert!(ended < finish.find("stop_runner || true").unwrap());
        // With a desktop, the session uses the user manager's bus instead of one of its own.
        let both = session_job(Os::LinuxArm64, Some(Desktop::X11), true, false);
        assert!(
            both.find("loginctl enable-linger runner").unwrap()
                < both.find("== desktop: x11").unwrap()
        );
        assert!(both.contains("  session=(bash -c \"$desktop\" desktop \"$shots\" x11)\n"));
    }

    #[test]
    fn a_wsl_run_imports_a_fresh_distribution_as_the_user_and_shuts_wsl_down_after() {
        let plain = windows_job(false, &["check"]);
        assert!(plain.contains("$wsl = $false\n"));
        assert!(!plain.contains("--import"));
        let job = session_job(Os::Windows, None, false, true);
        no_placeholder_left(&job);
        let body = here_string(&job, "body");
        assert!(body.contains("$wsl = $true\n"));
        // As the user (the body), never SYSTEM: the job's SYSTEM part has no WSL.
        let system = job.split("$body = @'\n").next().unwrap();
        assert!(!system.contains("wsl.exe"));
        let setup = body.split("  if ($wsl) {\n").nth(1).unwrap();
        let unregister = setup.find("Invoke-Step $wslExe @('--unregister', $name)").unwrap();
        let import = setup
            .find("Invoke-Step $wslExe @('--import', 'Ubuntu', \"$runDir\\wsl\", 'C:\\console-dev\\wsl\\ubuntu-24.04-rootfs.tar.gz', '--version', '2')")
            .unwrap();
        assert!(unregister < import);
        // An earlier run's WSL settings go before anything else of WSL starts (then the VM).
        let configs = setup.find("foreach ($config in '.wslconfig', '.wslgconfig') {").unwrap();
        let shutdown = setup.find("Invoke-Step $wslExe @('--shutdown')").unwrap();
        assert!(configs < shutdown && shutdown < unregister);
        assert!(setup.contains("throw \"$config could not be deleted\""));
        assert!(setup.contains(
            "'--exec', '/usr/sbin/useradd', '--create-home', '--shell', '/bin/bash', 'runner')"
        ));
        assert!(setup.contains("'printf ''\\n[user]\\ndefault=runner\\n'' >> /etc/wsl.conf'"));
        assert!(setup.contains(
            "Invoke-Step $wslExe @('--distribution', 'Ubuntu', '--exec', '/usr/bin/uname', '-a')"
        ));
        // --exec has no login shell's PATH (useradd in /usr/sbin was not found): every program
        // the setup runs in the distribution is named by its full path.
        for line in setup.lines().filter(|l| l.contains("'--exec', '")) {
            assert!(line.contains("'--exec', '/"), "{line}");
        }
        assert!(setup.contains("$env:CONSOLE_WSL_DISTRO = 'Ubuntu'"));
        assert!(setup.contains("$wslExe = 'C:\\Program Files\\WSL\\wsl.exe'"));
        // No argument has a double quote (Windows PowerShell 5.1 would mangle it).
        for line in setup.lines().filter(|l| l.contains("Invoke-Step $wslExe")) {
            assert!(!line.contains("\"") || line.contains("\"$runDir\\wsl\""), "{line}");
        }
        assert!(
            body.contains(
                "$status = Invoke-Logged 'C:\\Program Files\\WSL\\wsl.exe' @('--shutdown')"
            )
        );
    }

    #[test]
    fn a_windows_desktop_run_tells_the_command_its_desktop_and_screenshot_directory() {
        let body = here_string(&desktop_job(), "body").to_string();
        assert!(body.contains("  $env:CONSOLE_DESKTOP = 'windows'\n"));
        assert!(body.contains("  $env:CONSOLE_SCREENSHOTS = \"$results\\screenshots\"\n"));
    }

    #[test]
    fn the_wsl_image_bakes_in_two_parts_with_a_restart_and_checks_what_it_made() {
        let plain = bake(Os::Windows, &toolchain(), &source(), false);
        assert!(!plain.contains("wsl.msi") && !plain.contains("VirtualMachinePlatform"));
        assert!(plain.contains("EC2Launch.exe\" @('reset', '-c')"));
        assert!(plain.trim_end().ends_with("Write-Output '== image ready'"));
        let wsl = bake(Os::Windows, &toolchain(), &source(), true);
        no_placeholder_left(&wsl);
        let pins::WslPins { msi, rootfs } = pins::WSL;
        for pinned in [msi.url, msi.sha256, rootfs.url, rootfs.sha256] {
            assert!(wsl.contains(pinned), "{pinned}");
        }
        // The root file system into the developer cache after its permissions are set (so it is
        // read-only for the user and checked with it).
        let locked = wsl
            .find("Invoke-Native \"$system\\icacls.exe\" @($devCache, '/inheritance:r'")
            .unwrap();
        assert!(locked < wsl.find(rootfs.url).unwrap());
        assert!(wsl.contains(
            "Enable-WindowsOptionalFeature -Online -FeatureName $feature -All -NoRestart"
        ));
        assert!(wsl.contains("@('Microsoft-Windows-Subsystem-Linux', 'VirtualMachinePlatform')"));
        // The first part ends with a restart, not with the image's EC2Launch reset.
        assert!(!wsl.contains("EC2Launch.exe"));
        assert!(wsl.contains("& \"$system\\shutdown.exe\" /r /t 30"));
        let abort = wsl.find("shutdown.exe\" /a").unwrap();
        assert!(abort < wsl.find("shutdown.exe\" /r /t 30").unwrap());
        // The second part checks the features, the package, and the root file system, logs the
        // hypervisor's start, then ends as every Windows bake does.
        let finish = bake_wsl_finish();
        no_placeholder_left(&finish);
        assert!(finish.contains("if ($state -ne 'Enabled') { throw"));
        assert!(finish.contains("ProviderName = 'Microsoft-Windows-Hyper-V-Hypervisor'"));
        assert!(finish.contains(&format!("if (\"$version\" -ne '{}') {{ throw", msi.version)));
        assert!(finish.contains(&format!("if ($rootfs -ne '{}') {{ throw", rootfs.sha256)));
        assert!(finish.contains("EC2Launch.exe\" @('reset', '-c')"));
        assert!(finish.trim_end().ends_with("Write-Output '== image ready'"));
        let probe = bake_wsl_restarted();
        assert!(probe.contains(&format!("exit {NOT_RESTARTED}")));
        // Every Windows image gets the musl targets of the WSL agent.
        assert!(plain.contains("x86_64-unknown-linux-musl,aarch64-unknown-linux-musl"));
    }

    #[test]
    fn linux_images_carry_the_desktop_the_scenario_programs_and_powershell() {
        let linux = bake(Os::LinuxArm64, &toolchain(), &source(), false);
        no_placeholder_left(&linux);
        for package in LINUX_DESKTOP_PACKAGES.iter().chain(LINUX_SCENARIO_PACKAGES) {
            assert!(linux.contains(&format!(" {package}")), "{package}");
        }
        for package in [
            "xvfb",
            "mesa-vulkan-drivers",
            "at-spi2-core",
            "ibus-mozc",
            "sway",
            "wtype",
            "grim",
            "fonts-noto-cjk",
        ] {
            assert!(LINUX_DESKTOP_PACKAGES.contains(&package), "{package}");
        }
        let pwsh = pins::for_os(Os::LinuxArm64).linux_pwsh.unwrap();
        assert!(
            linux.contains(&format!("fetch '{}' '{}' \"$dl/pwsh.tar.gz\"", pwsh.url, pwsh.sha256))
        );
        // The bake checks the desktop tools as the runs use them (lavapipe, which GPUI renders
        // through, among them) and fails, saying which check, unless every check passes; any
        // other failing command says which one it was.
        assert!(linux.contains(&format!("(\n{LINUX_DESKTOP_CHECK}\n) || {{ echo \"bake failed:")));
        assert!(linux.starts_with("mkdir -p /var/console\n"));
        assert!(unwrapped(&linux).starts_with("set -Eeuo pipefail\n"));
        assert!(
            linux
                .contains("trap 'echo \"bake failed: line $LINENO: $BASH_COMMAND (exit $?)\"' ERR")
        );
        for check in [
            "check \"Xvfb serves $display (xdotool reaches it)\"",
            "check \"ImageMagick captures the display\"",
            "check \"lavapipe is a Vulkan device with the display (as GPUI's renderer sees it)\"",
            "grep -q \"deviceName *= *llvmpipe\"",
            "check \"a headless sway starts as runner, answers swaymsg, and grim captures it\" sudo -u runner",
            "echo \"check failed: $what (exit $status)\"",
            "trap - ERR",
        ] {
            assert!(LINUX_DESKTOP_CHECK.contains(check), "{check}");
        }
        // PowerShell's first start on a new builder: started once in the image as runner (after
        // its home is reset) and as root, and its files read once at every boot in the
        // background, as the Windows image reads its trees.
        let reset = linux.find("find \"$HOME\" -mindepth 1 -delete").unwrap();
        let warm = linux
            .find("sudo -u runner -H /usr/local/bin/pwsh -NoProfile -NonInteractive -Command exit")
            .unwrap();
        assert!(reset < warm);
        assert!(linux.contains("\n/usr/local/bin/pwsh -NoProfile -NonInteractive -Command exit\n"));
        assert!(linux.contains("systemctl enable console-hydrate.service\n"));
        assert!(linux.contains("Nice=19\nIOSchedulingClass=idle\n"));
        assert!(linux.contains("for tree in /opt/microsoft/powershell/7; do"));
        assert!(linux.contains("find -P \"$tree\" -xdev -type f -print0 | xargs -0 -r cat"));
        assert!(linux.contains("grep -q '^done ' /var/console/hydrate.log || {"));
        // Only trees the bake checks runner cannot write.
        for tree in LINUX_HYDRATE_TREES {
            assert!(tree.starts_with("/opt/microsoft/"), "{tree}");
        }
        // Root never deletes what runner could write: runner empties its directory itself.
        assert!(
            LINUX_DESKTOP_CHECK.contains("sudo -u runner find \"$runtime\" -mindepth 1 -delete")
        );
        assert!(!LINUX_DESKTOP_CHECK.contains("rm -rf"));
        // The checks come after runner exists, and no process of runner outlives them.
        let checks = linux.find(LINUX_DESKTOP_CHECK).unwrap();
        assert!(linux.find("useradd --create-home --shell /bin/bash runner").unwrap() < checks);
        assert!(linux[checks..].contains(
            "stop_runner || { echo \"processes of runner are left after the desktop checks\"; exit 1; }"
        ));
        let x64 = bake(Os::LinuxX64, &toolchain(), &source(), false);
        assert!(x64.contains(pins::for_os(Os::LinuxX64).linux_pwsh.unwrap().url));
    }

    #[test]
    fn a_gpu_builder_installs_only_a_validly_signed_driver_of_the_pinned_size_and_hash() {
        let driver = GpuDriver {
            url: "s3://bucket-1/bundles/nvidia/v/d.exe",
            region: "eu-north-1",
            size: 748_151_912,
            sha256: pins::NVIDIA_GRID.sha256,
        };
        let data = user_data(Os::Windows, true, Some(&driver));
        no_placeholder_left(&data);
        let gpu = data.split("# GPU builder:").nth(1).unwrap();
        let gpu = gpu.split("# Desktop builder:").next().unwrap();
        let download = gpu
            .find("s3 cp 's3://bucket-1/bundles/nvidia/v/d.exe' $driver --region 'eu-north-1'")
            .unwrap();
        let size = gpu.find("if ($size -ne 748151912)").unwrap();
        // The pinned SHA-256, as for every download of the farm: an older NVIDIA-signed
        // installer of the same size would pass the signature and size checks alone.
        let hash =
            gpu.find(&format!("if ($hash -ne '{}') {{ throw", pins::NVIDIA_GRID.sha256)).unwrap();
        assert!(gpu.contains("(Get-FileHash -Algorithm SHA256 -LiteralPath $driver)"));
        let signed = gpu.find("$signature.Status -ne 'Valid'").unwrap();
        let install = gpu.find("Start-Process -FilePath $driver").unwrap();
        assert!(download < size && size < hash && hash < signed && signed < install);
        assert!(gpu.contains("Disable-PnpDevice -Confirm:$false"));
        assert!(gpu.contains("-Name 'DisableStoreNvCplNotifications' -Value 1 -Type DWord"));
        assert!(
            gpu.contains(
                "Set-Content -Path 'C:\\console\\desktop-failed' -Value \"GPU driver: $_\""
            )
        );
        // Before the desktop setup, whose restart starts the driver.
        assert!(data.find("# GPU builder:").unwrap() < data.find("# Desktop builder:").unwrap());
        // Only a desktop builder gets it.
        assert!(!user_data(Os::Windows, false, Some(&driver)).contains("GPU builder"));
    }

    /// The words of a line of single-quoted shell words (`'a' 'b'\''c'`).
    fn parse_sh_words(line: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                ' ' => {}
                '\'' => {
                    let mut word = String::new();
                    loop {
                        match chars.next() {
                            Some('\'') => {
                                // `'\''` continues the word with a literal quote.
                                if chars.peek() == Some(&'\\') {
                                    chars.next();
                                    assert_eq!(chars.next(), Some('\''));
                                    assert_eq!(chars.next(), Some('\''));
                                    word.push('\'');
                                } else {
                                    break;
                                }
                            }
                            Some(other) => word.push(other),
                            None => panic!("unterminated word in {line}"),
                        }
                    }
                    words.push(word);
                }
                other => panic!("unquoted character {other:?} in {line}"),
            }
        }
        words
    }

    /// The strings of a PowerShell array literal of single-quoted strings (`@('a', 'b''c')`).
    fn parse_ps_array(text: &str) -> Vec<String> {
        let quote = |c: char| matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}');
        let inner = text.strip_prefix("@(").and_then(|t| t.strip_suffix(')')).unwrap();
        let mut items = Vec::new();
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c == ',' || c == ' ' {
                continue;
            }
            assert!(quote(c), "unquoted character {c:?} in {text}");
            let mut item = String::new();
            loop {
                let c = chars.next().unwrap();
                if quote(c) {
                    if chars.peek() == Some(&c) {
                        chars.next();
                        item.push(c);
                    } else {
                        break;
                    }
                } else {
                    item.push(c);
                }
            }
            items.push(item);
        }
        items
    }

    #[test]
    fn fill_substitutes_once_and_never_rescans_values() {
        let text = fill("a @X@ b @Y@ @Z@ c@d @(e)", &[("X", "@Y@".into()), ("Y", "y".into())]);
        assert_eq!(text, "a @Y@ b y @Z@ c@d @(e)");
    }

    #[test]
    fn linux_cargo_arguments_appear_once_as_quoted_words_of_an_array() {
        let script = linux_job_with(NASTY, false);
        let lines: Vec<&str> = script.lines().filter(|l| l.starts_with("cargo_args=(")).collect();
        assert_eq!(lines.len(), 1);
        let inner = lines[0].strip_prefix("cargo_args=(").unwrap().strip_suffix(')').unwrap();
        assert_eq!(parse_sh_words(inner), NASTY);
        // The arguments are only ever expanded from the array, never pasted into other code.
        assert!(script.contains("\necho \"== cargo ${cargo_args[*]}\"\n"));
        assert!(script.contains(" /opt/cargo/bin/cargo \"${cargo_args[@]}\" 2>&1 \\\n  | tee"));
        // Distinctive arguments only: a lone quote naturally occurs elsewhere in the script.
        let special =
            |a: &&&str| a.len() >= 4 && a.chars().any(|c| !c.is_ascii_alphanumeric() && c != '-');
        let outside = script.replace(lines[0], "");
        for arg in NASTY.iter().filter(special) {
            assert!(!outside.contains(arg), "{arg} appears outside the array");
        }
    }

    /// Bash for running script fragments: Git Bash at its fixed place on Windows (never a PATH
    /// lookup, which could start WSL), `/bin/bash` elsewhere.
    fn real_bash() -> Option<std::path::PathBuf> {
        let path = if std::env::consts::OS == "windows" {
            std::path::PathBuf::from(r"C:\Program Files\Git\bin\bash.exe")
        } else {
            std::path::PathBuf::from("/bin/bash")
        };
        path.is_file().then_some(path)
    }

    #[test]
    fn bash_evaluates_the_quoted_arguments_to_exactly_the_given_words() {
        let Some(bash) = real_bash() else {
            eprintln!("SKIP: no bash at the fixed location (Git Bash on Windows, /bin/bash)");
            return;
        };
        let script = linux_job_with(NASTY, false);
        let array = script.lines().find(|l| l.starts_with("cargo_args=(")).unwrap();
        let echo = script.lines().find(|l| l.starts_with("echo \"== cargo ")).unwrap();
        let fragment = format!("{array}\n{echo}\nprintf '[%s]\\n' \"${{cargo_args[@]}}\"\n");
        let output = std::process::Command::new(&bash)
            .args(["--norc", "--noprofile", "-c", &fragment])
            .output()
            .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let mut expected = format!("== cargo {}\n", NASTY.join(" "));
        for arg in NASTY {
            expected.push_str(&format!("[{arg}]\n"));
        }
        assert_eq!(text, expected, "bash ran or changed something it must not");
    }

    /// The bash script inside the here-document of [`wrap_bash`].
    fn unwrapped(script: &str) -> &str {
        script
            .split("<<'CONSOLE_SCRIPT_EOF'\n")
            .nth(1)
            .unwrap()
            .split("CONSOLE_SCRIPT_EOF\n")
            .next()
            .unwrap()
    }

    /// The text of the PowerShell here-string assigned to `$name` in `script`.
    fn here_string<'s>(script: &'s str, name: &str) -> &'s str {
        let start = format!("${name} = @'\n");
        script.split(start.as_str()).nth(1).unwrap().split("\n'@\n").next().unwrap()
    }

    #[test]
    fn every_generated_script_parses_as_bash_or_powershell() {
        let dir = tempfile::tempdir().unwrap();
        // Bash: syntax only (`-n` reads the script and runs nothing).
        if let Some(bash) = real_bash() {
            let linux_bake = bake(Os::LinuxArm64, &toolchain(), &source(), false);
            let plain_job = linux_job(false);
            let x11 = session_job(Os::LinuxArm64, Some(Desktop::X11), false, false);
            let sway = session_job(Os::LinuxX64, Some(Desktop::Sway), true, false);
            let session = x11
                .split("<<'CONSOLE_DESKTOP_EOF'\n")
                .nth(1)
                .unwrap()
                .split("\nCONSOLE_DESKTOP_EOF\n")
                .next()
                .unwrap()
                .to_string();
            let scripts = [
                ("user-data.sh", user_data(Os::LinuxArm64, false, None)),
                ("job.sh", unwrapped(&plain_job).to_string()),
                (
                    "direct-job.sh",
                    unwrapped(&direct_job(Os::LinuxArm64, &["nextest"], &["x"])).to_string(),
                ),
                ("x11-job.sh", unwrapped(&x11).to_string()),
                ("sway-manager-job.sh", unwrapped(&sway).to_string()),
                ("desktop-session.sh", session),
                ("desktop-check.sh", LINUX_DESKTOP_CHECK.to_string()),
                (
                    "hydrate.sh",
                    fill(
                        SH_HYDRATE,
                        &[("ROOT_PATH", LINUX_ROOT_PATH.into()), ("TREES", "/x".into())],
                    ),
                ),
                ("bake.sh", unwrapped(&linux_bake).to_string()),
            ];
            for (name, text) in scripts {
                let path = dir.path().join(name);
                std::fs::write(&path, text).unwrap();
                let output = std::process::Command::new(&bash)
                    .args(["--norc", "--noprofile", "-n"])
                    .arg(&path)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{name}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        } else {
            eprintln!("SKIP: no bash at the fixed location (Git Bash on Windows, /bin/bash)");
        }
        // PowerShell: Windows PowerShell's own parser; nothing runs.
        let powershell =
            std::path::PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
        if !powershell.is_file() {
            eprintln!("SKIP: no Windows PowerShell at its fixed location");
            return;
        }
        let job = windows_job(false, &["nextest", "run"]);
        let windows_bake = bake(Os::Windows, &toolchain(), &source(), false);
        let windows_data = user_data(Os::Windows, true, None);
        let trial_job = trial::job(&trial::TrialJob {
            run_id: "20261119-101500-ab12",
            bucket: "b",
            timeout_minutes: 120,
        });
        let data = windows_data
            .strip_prefix("<powershell>\n")
            .unwrap()
            .strip_suffix("</powershell>\n")
            .unwrap();
        let wsl_job = session_job(Os::Windows, Some(Desktop::Windows), false, true);
        let wsl_bake = bake(Os::Windows, &toolchain(), &source(), true);
        let driver =
            GpuDriver { url: "s3://b/bundles/nvidia/v/d.exe", region: "r", size: 1, sha256: "ab" };
        let gpu_user_data = user_data(Os::Windows, true, Some(&driver));
        let gpu_data = gpu_user_data
            .strip_prefix("<powershell>\n")
            .unwrap()
            .strip_suffix("</powershell>\n")
            .unwrap();
        let scripts = [
            ("user-data.ps1", data.to_string()),
            ("guard.ps1", here_string(data, "guard").to_string()),
            ("probe.ps1", desktop_probe()),
            ("job.ps1", job.clone()),
            ("body.ps1", here_string(&job, "body").to_string()),
            ("desktop-job.ps1", desktop_job()),
            ("system-job.ps1", windows_job(true, &["check"])),
            ("bake.ps1", windows_bake.clone()),
            ("bake-build.ps1", here_string(&windows_bake, "buildScript").to_string()),
            ("bake-check.ps1", here_string(&windows_bake, "checkScript").to_string()),
            ("bake-settings.ps1", here_string(&windows_bake, "settingsScript").to_string()),
            (
                "hydrate.ps1",
                format!("$trees = @('C:\\x')\r\n{}", here_string(&windows_bake, "hydrateBody")),
            ),
            ("trial-job.ps1", trial_job.clone()),
            ("trial-body.ps1", here_string(&trial_job, "body").to_string()),
            ("read-kept.ps1", read_kept("20261119-101500-ab12")),
            ("wsl-job.ps1", wsl_job.clone()),
            ("wsl-body.ps1", here_string(&wsl_job, "body").to_string()),
            ("wsl-bake.ps1", wsl_bake),
            ("wsl-restarted.ps1", bake_wsl_restarted()),
            ("wsl-finish.ps1", bake_wsl_finish()),
            ("gpu-user-data.ps1", gpu_data.to_string()),
        ];
        for (name, text) in scripts {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let parse = format!(
                "$t = $null; $e = $null; $null = [System.Management.Automation.Language.Parser]::ParseFile('{}', [ref]$t, [ref]$e); \
                 foreach ($x in $e) {{ '{{0}}: {{1}}' -f $x.Extent.StartLineNumber, $x.Message }}; exit $e.Count",
                path.display()
            );
            let output = std::process::Command::new(&powershell)
                .args(["-NoProfile", "-NonInteractive", "-Command", &parse])
                .output()
                .unwrap();
            assert!(output.status.success(), "{name}: {}", String::from_utf8_lossy(&output.stdout));
        }
    }

    #[test]
    fn the_linux_job_runs_quoted_cargo_arguments_as_runner_in_its_working_directory() {
        let script = linux_job(false);
        no_placeholder_left(&script);
        assert!(script.starts_with("mkdir -p /var/console\ncat > /var/console/job-20261115"));
        assert!(script.ends_with("exec bash /var/console/job-20261115-190405-ab12.sh\n"));
        assert_eq!(script.matches("\nCONSOLE_SCRIPT_EOF\n").count(), 1);
        assert!(script.contains("\nas_user=(sudo -u runner -H)\n"));
        assert!(script.contains("\ncargo_args=('nextest' 'run' '-E' 'test(it'\\''s)')\n"));
        assert!(script.contains("\n\"${as_user[@]}\" id\n"));
        assert!(script.contains(
            "if [ \"${#as_user[@]}\" -gt 0 ]; then chown runner:runner \"$work\" || exit; fi"
        ));
        assert!(script.contains("runs=/var/console/runs\nwork=\"$runs/$run\""));
        assert!(script.contains("SCCACHE_S3_KEY_PREFIX='cache/linux-arm64/'"));
        assert!(script.contains("SCCACHE_SERVER_PORT=4226"));
        assert!(script.contains("--recursive --no-follow-symlinks"));
        assert!(script.contains("if [ \"$status\" -eq 194 ]; then"));
        assert!(script.contains("trap finish EXIT"));
        // The command timeout (60 minutes here) bounds both commands; SSM's own limit is longer.
        assert!(script.contains("\ndeadline=$(( $(date +%s) + 3600 ))\n"));
        assert!(script.contains(
            " timeout -k 60 \"$(left)\" \"${session[@]}\" /opt/cargo/bin/cargo \"${cargo_args[@]}\""
        ));
        assert!(script.contains("\nprepare_args=()\n"), "no command before cargo");
        assert!(script.contains("RUSTC_WRAPPER=/opt/cargo/bin/sccache"));
    }

    #[test]
    fn root_never_runs_runner_owned_programs_or_follows_runner_made_links() {
        let script = linux_job(false);
        // Root's PATH is the fixed system PATH; /opt/cargo/bin appears only in build_env.
        assert!(script.contains(&format!("\nexport PATH={LINUX_ROOT_PATH}\n")));
        assert!(!LINUX_ROOT_PATH.contains("/opt"));
        // Every program of the toolchain runs as the user, through build_env: no line of root's
        // runs one.
        let build_env = script.split("\nbuild_env=(").nth(1).unwrap().split(")\n").next().unwrap();
        for line in script.lines().filter(|l| !l.trim_start().starts_with('#')) {
            let in_build_env = line.starts_with("build_env=(") || build_env.contains(line.trim());
            if line.contains("/opt/cargo/bin") && !in_build_env {
                assert!(line.contains("\"${as_user[@]}\" \"${build_env[@]}\""), "{line}");
            }
        }
        assert!(script.contains(&format!("build_env=(env RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:{LINUX_ROOT_PATH}")));
        // The build's results are collected and uploaded by the user that made them.
        assert!(script.contains(
            "\"${as_user[@]}\" \"${build_env[@]}\" bash -c \"$collect\" collect \"$work\""
        ));
        let collect = script.split("collect='").nth(1).unwrap().split("'\n").next().unwrap();
        assert!(collect.contains("find nextest -type f -name junit.xml -exec cp --parents"));
        assert!(collect.contains("aws s3 cp \"$stage\" \"$2\" --recursive --no-follow-symlinks"));
        assert!(!collect.contains("@"), "the collect script holds no substituted value");
        // Root itself uploads only its own output directory.
        assert!(script.contains(
            "aws s3 cp \"$out\" \"s3://$bucket/results/$run/\" --recursive --no-follow-symlinks"
        ));
    }

    #[test]
    fn the_linux_job_runs_as_root_only_with_as_system() {
        let script = linux_job(true);
        assert!(script.contains("\nas_user=()\n"));
        assert!(script.contains("SCCACHE_SERVER_PORT=4227"));
    }

    #[test]
    fn the_windows_job_starts_a_limited_password_task_for_the_standard_user() {
        let script = windows_job(false, &["nextest", "run", "-p", "console-domain"]);
        no_placeholder_left(&script);
        assert!(script.contains("$runDir = 'C:\\r\\r1'"));
        assert!(script.contains("$files = 'C:\\console\\runs\\r1'"));
        assert!(script.contains("$asSystem = $false\n"));
        assert!(
            script.contains("-User 'console-runner' -Password $password -RunLevel Limited -Force")
        );
        assert!(script.contains("Remove-Variable -Name password\n"));
        assert!(script.contains(
            "$action = New-ScheduledTaskAction -Execute $powershell -Argument \"-NoProfile -NonInteractive -File $taskScript\""
        ));
        // The password is made on the instance: no value travels in the script.
        assert!(script.contains("$password = New-Password\n"));
        assert!(script.contains("return [Convert]::ToBase64String($bytes) + 'aA1!'"));
        assert!(script.contains("$desktop = $false\n"));
        // The image's pinned libraries, found the way a developer's PC finds them.
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(body.contains("$env:CONSOLE_DEV_CACHE = 'C:\\console-dev'\n"));
        assert!(body.contains("$env:CONSOLE_REQUIRE_PINNED_CONPTY = '1'\n"));
        assert!(body.contains("if ($false) { $env:CONSOLE_REQUIRE_DETACHMENT = '1' }"));
        assert!(script.contains("New-TimeSpan -Minutes $timeoutMinutes"));
        assert!(script.contains("$timeoutMinutes = 45\n"));
        assert!(script.contains("$cargoArgs = @('nextest', 'run', '-p', 'console-domain')"));
        assert!(script.contains("$env:SCCACHE_S3_KEY_PREFIX = 'cache/windows/'"));
        assert!(script.contains("$env:SCCACHE_SERVER_PORT = '4226'"));
        assert!(script.contains(
            "Invoke-Step \"$env:SystemRoot\\System32\\whoami.exe\" @('/user', '/groups')"
        ));
        assert!(script.trim_end().ends_with("exit $code"));
        // The body travels inside a single-quoted here-string: no line of it may end the string.
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(body.contains("$ErrorActionPreference = 'Stop'"));
        assert!(!body.lines().any(|line| line.starts_with("'@")));
    }

    #[test]
    fn the_windows_job_unregisters_its_task_and_the_user_uploads_the_results() {
        let script = windows_job(false, &["check"]);
        // The wrapper's finally block is the last one in the script.
        let cleanup = script.rsplit("} finally {\n  $ErrorActionPreference = 'Continue'").next();
        let cleanup = cleanup.expect("the outer finally block");
        assert!(cleanup.contains("Stop-ScheduledTask -TaskName $taskName"));
        assert!(cleanup.contains("Unregister-ScheduledTask -TaskName $taskName -Confirm:$false"));
        assert!(cleanup.contains("Write-Output \"== task $taskName unregistered\""));
        assert!(script.contains("if ($code -eq 3010) {"));
        // A merged stderr line is printed as its text, never as a raw error record (an empty one
        // would print as "System.Management.Automation.RemoteException").
        let bake = bake(Os::Windows, &toolchain(), &source(), false);
        for text in [&script, &bake] {
            assert!(!text.contains("ForEach-Object { \"$_\" }"));
            assert!(!text.contains("ForEach-Object { $log.WriteLine(\"$_\") }"));
        }
        // The results, the log and the status included, are uploaded by the user's own task;
        // SYSTEM uploads nothing.
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(body.contains("Copy-Results 'nextest' 'junit.xml'"));
        assert!(body.contains(
            "@('s3', 'cp', $results, \"s3://$bucket/results/$run/\", '--recursive', '--no-follow-symlinks', '--only-show-errors')"
        ));
        assert!(
            body.contains(
                "@('s3', 'cp', \"$files\\job.log\", \"s3://$bucket/results/$run/job.log\""
            )
        );
        assert!(body.contains(
            "@('s3', 'cp', \"$files\\exit-code\", \"s3://$bucket/results/$run/exit-code\""
        ));
        // The log is closed before the upload reads it (the CLI cannot read an open file).
        assert!(
            body.find("  $log.Close()\n").unwrap()
                < body.find("$uploadOutput += & $aws @upload").unwrap()
        );
        let wrapper = script.replace(body, "");
        assert!(!wrapper.contains("Copy-Results") && !wrapper.contains("s3"));
    }

    #[test]
    fn the_windows_system_part_calls_programs_by_full_path_and_limits_the_runner() {
        let script = windows_job(false, &["check"]);
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        let wrapper = script.replace(body, "");
        assert!(
            wrapper.contains(
                "$env:Path = \"$system;$env:SystemRoot;$system\\WindowsPowerShell\\v1.0\""
            )
        );
        assert!(
            wrapper.contains("$powershell = \"$system\\WindowsPowerShell\\v1.0\\powershell.exe\"")
        );
        assert!(wrapper.contains("-Execute $powershell"));
        for bare in ["& cmd", "& aws", "& icacls", "'powershell.exe'", "& shutdown", "& sccache"] {
            assert!(!wrapper.contains(bare), "bare call {bare} in the SYSTEM part");
        }
        // Task scripts live where only SYSTEM and Administrators can write.
        assert!(wrapper.contains("$taskScript = 'C:\\console\\tasks\\task.ps1'"));
        // console-runner gets the run's new directory while it is empty, and nothing else.
        let made = wrapper.find("New-Item -ItemType Directory -Path $runDir | Out-Null").unwrap();
        let owner =
            wrapper.find("& \"$system\\icacls.exe\" $runDir /setowner 'console-runner'").unwrap();
        let grant = wrapper
            .find("& \"$system\\icacls.exe\" $runDir /grant 'console-runner:(OI)(CI)M'")
            .unwrap();
        let task = wrapper.find("Start-ScheduledTask -TaskName $taskName").unwrap();
        assert!(made < owner && owner < grant && grant < task);
        assert_eq!(
            wrapper.matches("icacls.exe").count(),
            2 + PS_RUN_FILE.matches("icacls.exe").count()
        );
    }

    #[test]
    fn system_reads_only_its_own_run_files_through_handles_it_opened_first() {
        let script = windows_job(false, &["check"]);
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        let wrapper = script.replace(body, "");
        // Made by SYSTEM in a directory of its own, opened, and only then does the user get the
        // run's directory.
        assert!(script.contains("$files = 'C:\\console\\runs\\r1'"));
        let log = wrapper.find("$logFile = Open-RunFile (Join-Path $files 'job.log')").unwrap();
        let exit = wrapper.find("$exitFile = Open-RunFile (Join-Path $files 'exit-code')").unwrap();
        let grant = wrapper.find("/grant 'console-runner:(OI)(CI)M'").unwrap();
        assert!(log < grant && exit < grant);
        // The runner may read and write them; not delete, rename, re-permission, or own them.
        assert!(PS_RUN_FILE.contains(
            "/inheritance:r /grant:r '*S-1-5-18:F' '*S-1-5-32-544:F' 'console-runner:(R,W)'"
        ));
        // Read share and write share, no delete share: nobody renames or deletes it meanwhile.
        assert!(
            PS_RUN_FILE
                .contains("New-Object System.IO.FileStream($Path, 'Open', 'Read', 'ReadWrite', 1)")
        );
        // Every read goes through those handles; nothing of the run is opened by name.
        assert!(wrapper.contains("$bytes = Read-RunFile $logFile $script:position"));
        assert!(wrapper.contains("Read-RunFile $exitFile 0"));
        for by_name in ["Get-Content", "Test-Path $exitFile", "Select-String"] {
            assert!(!wrapper.replace(PS_STOP_RUNNER, "").contains(by_name), "{by_name}");
        }
        // The user's part writes the exit code into the file as it is, sharing it with SYSTEM's
        // handle (re-creating it, as Set-Content does, fails while SYSTEM holds it).
        assert!(body.contains(
            "New-Object System.IO.FileStream(\"$files\\exit-code\", 'Open', 'Write', 'ReadWrite')"
        ));
        assert!(body.contains("$log.WriteLine(\"error: writing exit-code: $_\")"));
        // At the end SYSTEM closes its handles and deletes only its own two files.
        let cleanup = wrapper.rsplit("} finally {\n  $ErrorActionPreference = 'Continue'").next();
        let cleanup = cleanup.unwrap();
        let closed = cleanup.find("$logFile.Dispose()").unwrap();
        let deleted = cleanup
            .find("foreach ($name in 'job.log', 'exit-code') { try { [System.IO.File]::Delete((Join-Path $files $name)) } catch { } }")
            .unwrap();
        assert!(closed < deleted);
        assert!(cleanup.contains("try { [System.IO.Directory]::Delete($files) } catch { }"));
    }

    #[test]
    fn a_run_marks_the_builder_active_at_its_start_and_end() {
        for script in [windows_job(false, &["check"]), desktop_job(), windows_job(true, &["x"])] {
            let mark = "[System.IO.File]::WriteAllText('C:\\console\\last-activity', $run)";
            assert_eq!(script.matches(mark).count(), 2);
            // Before the job's try block, where an error ends the run, and in its cleanup.
            assert!(script.find(mark).unwrap() < script.find("\ntry {\n  Clear-Runner\n").unwrap());
            assert!(script.contains(&format!("  {mark}\n}}\n")));
            assert!(!script.contains("Set-Activity"));
        }
        let linux = linux_job(false);
        assert!(linux.contains("touch \"/var/console/active/$run\" /var/console/last-activity"));
        assert!(linux.contains("  touch /var/console/last-activity\n"));
    }

    #[test]
    fn system_and_root_never_delete_or_walk_what_the_user_can_write() {
        let windows = windows_job(false, &["check"]);
        let body = windows.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        let wrapper = windows.replace(body, "");
        // No deleting, taking back, or walking of a run's tree by SYSTEM.
        for never in ["Remove-Tree", "takeown", "rmdir", "Remove-Item -Recurse", "Get-ChildItem"] {
            assert!(!wrapper.contains(never), "{never} in the SYSTEM part");
        }
        // Each run gets a new directory named after it, under SYSTEM's C:\r; the user's next run
        // deletes the earlier ones, as the user, and only names of runs.
        assert!(windows.contains("$runDir = 'C:\\r\\r1'"));
        assert!(body.contains(
            "Get-ChildItem -LiteralPath 'C:\\r' -Directory -Force -ErrorAction SilentlyContinue | Where-Object { $_.Name -match '^\\d{8}-\\d{6}-[0-9a-f]{4}$' -and $_.Name -ne $run }"
        ));
        assert!(body.contains("Invoke-Logged \"$env:SystemRoot\\System32\\cmd.exe\" @('/d', '/c', 'rmdir', '/s', '/q', $old.FullName)"));
        let deleting = body.find("foreach ($old in").unwrap();
        assert!(body[..deleting].contains("  if ($asUser) {\n"), "only as the user");
        assert!(windows_job(true, &["x"]).contains("$asUser = $false\n"));
        // SYSTEM frees no space; a nearly full builder is reported for the client to retire.
        assert!(wrapper.contains("$minFreeGiB = 30\n"));
        assert!(wrapper.contains(&format!(
            "if ($free -lt $minFreeGiB) {{ Write-Output ('{BUILDER_FULL} {{0:N1}} GiB free, less than {{1}} GiB' -f $free, $minFreeGiB) }}"
        )));
        // Linux: a new directory, made by root and given to the user while empty; root never
        // deletes it (a Linux builder serves one run) and runs git only as the user.
        let linux = linux_job(false);
        let code: Vec<&str> =
            linux.lines().filter(|line| !line.trim_start().starts_with('#')).collect();
        assert!(code.contains(&"mkdir -m 0700 \"$work\" || exit"));
        for line in &code {
            if line.contains("$work") && line.contains("rm ") {
                panic!("root deletes the run's directory: {line}");
            }
            if line.contains("git ") && !line.trim_start().starts_with("echo") {
                assert!(line.contains("\"${as_user[@]}\" git"), "{line}");
            }
        }
        assert!(linux.contains("\"${as_user[@]}\" bash -c \"$junit\" junit \"$work\" || exit"));
        assert!(!linux.contains("chown -R"));
    }

    #[test]
    fn jobs_report_a_spot_interruption_for_the_client_to_retry() {
        // A reclaimed spot builder shuts down, which ends the build (Windows: the task, with
        // result 0x00041306); the job says why, from the interruption notice.
        let windows = windows_job(false, &["check"]);
        assert!(windows.contains(
            "$action = Invoke-RestMethod -UseBasicParsing -TimeoutSec 5 -Uri 'http://169.254.169.254/latest/meta-data/spot/instance-action'"
        ));
        let stopped = windows.find("error: the job stopped without an exit code").unwrap();
        let asked = windows.find("$interruption = Get-SpotInterruption").unwrap();
        assert!(stopped < asked);
        assert!(windows.contains(&format!(
            "if ($interruption) {{ Write-Output \"{BUILDER_LOST} spot interruption $interruption\" }}"
        )));
        let linux = linux_job(false);
        let finish = linux.find("finish() {").unwrap();
        assert!(finish < linux.find("meta-data/spot/instance-action) || action=").unwrap());
        assert!(linux.contains("  if [ \"$code\" != 0 ]; then\n"));
        assert!(linux.contains(&format!(
            "if [ -n \"$action\" ]; then echo \"{BUILDER_LOST} spot interruption $action\"; fi"
        )));
    }

    #[test]
    fn processes_of_the_user_end_between_runs_as_hygiene() {
        // Windows: the user's own scheduled tasks and its processes, round after round, best
        // effort; what is left is reported, never a reason for SYSTEM to touch anything.
        let stop = PS_STOP_RUNNER;
        let tasks = stop.find("Unregister-ScheduledTask -TaskName $task.TaskName").unwrap();
        let kill =
            stop.find("foreach ($process in $left) { try { $process.Kill() } catch { } }").unwrap();
        assert!(tasks < kill);
        assert!(stop.contains("for ($round = 0; $round -lt 30; $round++) {"));
        // Done only when a round found no process and, after its kills, no task is registered.
        let listed_again = stop[kill..].find("    $tasks = @(Get-ScheduledTask").unwrap() + kill;
        let done =
            stop.find("    if ($left.Count -eq 0 -and $tasks.Count -eq 0) { return }\n").unwrap();
        assert!(kill < listed_again && listed_again < done);
        assert!(stop.contains("'task ' + $_.TaskPath + $_.TaskName"));
        assert!(!stop.contains("throw"));
        for script in [windows_job(false, &["check"]), desktop_job(), windows_job(true, &["x"])] {
            assert!(script.contains(stop));
            assert!(script.contains("\ntry {\n  Clear-Runner\n"));
            assert!(
                script.contains("  try { Clear-Runner } catch { Write-Output \"note: $_\" }\n")
            );
            assert!(script.contains(
                "Write-Output ('note: console-runner still has: ' + ($left -join ', '))"
            ));
        }
        // Linux: the processes, then the crontab (a killed process cannot add one after its
        // removal), then the check, round after round.
        let sh = SH_STOP_RUNNER;
        let pkill = sh.find("pkill -KILL -u runner").unwrap();
        let crontab = sh.find("crontab -r -u runner").unwrap();
        assert!(pkill < crontab && crontab < sh.find("if ! pgrep -u runner").unwrap());
        assert!(sh.contains("for round in $(seq 30); do"));
        let linux = linux_job(false);
        assert!(linux.contains(sh));
        assert!(linux.contains("  stop_runner || true\n"));
        // The bakes end the user's processes before they copy what it built.
        let windows = bake(Os::Windows, &toolchain(), &source(), false);
        let built =
            windows.find("Unregister-ScheduledTask -TaskName 'console-bake-build'").unwrap();
        let stopped = windows[built..]
            .find("$left = @(Stop-Runner)\nif ($left.Count -gt 0) { throw")
            .unwrap()
            + built;
        assert!(stopped < windows.find("\nforeach ($pinned in @(").unwrap());
        // Nothing of the user is left in an image: no process, no task, no crontab.
        assert!(windows.contains("if ($runnerTasks.Count -gt 0) { throw"));
        assert!(
            windows
                .find("Write-Output 'ok: console-runner has no process and no scheduled task'")
                .unwrap()
                < windows.find("EC2Launch.exe").unwrap()
        );
        let linux = bake(Os::LinuxArm64, &toolchain(), &source(), false);
        assert!(linux.contains(
            "if crontab -l -u runner > /dev/null 2>&1 || [ -e /var/spool/cron/crontabs/runner ]; then"
        ));
        assert!(
            linux.find("echo \"ok: runner has no process and no crontab\"").unwrap()
                < linux.find("apt-get clean").unwrap()
        );
        let built = linux.find("' build \"$bake\" \"$dl/src.bundle\" 'xtask' 'vt'").unwrap();
        let stopped = linux.find("\nstop_runner || { echo \"processes of runner are left; what it built is not taken\"; exit 1; }\n").unwrap();
        assert!(built < stopped && stopped < linux.find("\ninstall_vt '").unwrap());
    }

    #[test]
    fn a_run_cannot_change_what_a_later_run_executes_or_reads() {
        let script = windows_job(false, &["check"]);
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        // An explicit environment, made by SYSTEM for the run, replaces what the task inherited.
        assert!(script.contains("    Write-RunEnvironment\n"));
        let made = script
            .split("function Write-RunEnvironment {")
            .nth(1)
            .unwrap()
            .split("\n}\n")
            .next()
            .unwrap();
        assert!(made.contains("[Environment]::GetEnvironmentVariables('Machine')"));
        assert!(made.contains("ProfileList\\$sid"));
        assert!(!made.contains("'User'") && !made.contains("HKCU"));
        // PowerShell's own modules, before any command runs.
        assert!(body.starts_with(
            "[Environment]::SetEnvironmentVariable('PSModulePath', \"$PSHOME\\Modules\", 'Process')\n$ErrorActionPreference = 'Stop'\n"
        ));
        assert!(made.contains("$values['PSModulePath'] = \"$PSHOME\\Modules\""));
        assert!(body.contains("\n$asUser = $true\nif ($asUser) {\n"));
        // What the logon gave is logged, then replaced.
        let logged = body.find("  $logonEnvironment = (@('USERPROFILE'").unwrap();
        assert!(logged < body.find("[Environment]::SetEnvironmentVariable($name, $null)").unwrap());
        assert!(body.contains(
            "if ($asUser) { $log.WriteLine(\"logon environment (replaced): $logonEnvironment\") }"
        ));
        assert!(body.contains("foreach ($name in @([Environment]::GetEnvironmentVariables().Keys)) { [Environment]::SetEnvironmentVariable($name, $null) }"));
        assert!(windows_job(true, &["x"]).contains("\n$asUser = $false\n"));
        // Git's global configuration is an empty file of SYSTEM's; the programs of the
        // toolchain are called by full path.
        assert!(body.contains("$env:GIT_CONFIG_GLOBAL = 'C:\\console\\tasks\\empty.gitconfig'"));
        assert!(
            script.contains(
                "[System.IO.File]::WriteAllText('C:\\console\\tasks\\empty.gitconfig', '')"
            )
        );
        assert!(
            body.contains("$code = Invoke-Logged 'C:\\rust\\cargo\\bin\\cargo.exe' $cargoArgs")
        );
        assert!(body.contains("$env:RUSTC_WRAPPER = $sccache"));
        assert!(!body.contains("Invoke-Step 'git'") && !body.contains("& sccache"));
        // Every task's PowerShell runs without profiles.
        let desktop = desktop_job();
        let data = user_data(Os::Windows, true, None);
        let baked = bake(Os::Windows, &toolchain(), &source(), false);
        for text in [&script, &desktop, &data, &baked] {
            let tasks: Vec<&str> = text
                .lines()
                .filter(|l| l.contains("New-ScheduledTaskAction -Execute $powershell"))
                .collect();
            assert!(!tasks.is_empty());
            for line in tasks {
                assert!(
                    line.contains("-Argument \"-NoProfile ")
                        || line.contains("-Argument '-NoProfile "),
                    "{line}"
                );
            }
        }
        // The toolchain and the cargo configuration are SYSTEM's / root's; the user may add to
        // CARGO_HOME but not replace or delete what is there.
        let windows = bake(Os::Windows, &toolchain(), &source(), false);
        assert!(windows.contains(
            "New-Item -ItemType HardLink -Path 'C:\\rust\\cargo\\config' -Value 'C:\\rust\\cargo\\config.toml'"
        ));
        assert!(windows.contains("foreach ($dir in 'C:\\rust', 'C:\\.cargo') {"));
        // rustup's proxies are plain files (hard links), not links, before the checks.
        let proxies = windows
            .find("New-Item -ItemType HardLink -Path $proxy.FullName -Value $target")
            .unwrap();
        assert!(proxies < windows.find("foreach ($dir in 'C:\\rust', 'C:\\.cargo') {").unwrap());
        assert!(windows.contains("if ((Split-Path -Parent $target) -ne $cargoBin -or"));
        // A recursive check returns its findings unrolled: an empty result is no finding.
        assert!(windows.contains("  return $found\n") && !windows.contains("return ,$found"));
        assert!(windows.contains(
            "foreach ($entry in @(Get-ChildItem -LiteralPath 'C:\\rust\\cargo' -Force)) {"
        ));
        assert!(windows.contains("@('C:\\rust\\cargo', '/grant', 'console-runner:(WD,AD)', 'console-runner:(OI)(CI)(IO)M')"));
        assert!(!windows.contains("@('C:\\rust', '/grant', 'console-runner"));
        assert!(windows.contains("Test-Report 'toolchain: cargo cache writable'"));
        assert!(windows.contains("if ($report -match '^toolchain: .* ALLOWED$') { throw"));
        // The user's per-user state is not locked (accepted, see "Threat model"): the bake
        // neither changes its registry nor deletes its profile.
        assert!(!windows.contains("Remove-CimInstance") && !windows.contains("Set-Acl"));
        let linux = bake(Os::LinuxArm64, &toolchain(), &source(), false);
        assert!(linux.contains("ln -f /opt/cargo/config.toml /opt/cargo/config\nchown -R -h root:root /opt/rustup /opt/cargo\nchmod -R go-w /opt/rustup /opt/cargo\nchgrp runner /opt/cargo\nchmod 1775 /opt/cargo\n"));
        assert!(
            linux.contains(
                "install -d -o runner -g runner -m 0755 /opt/cargo/registry /opt/cargo/git"
            )
        );
        assert!(!linux.contains("chown -R runner:runner /opt"));
        assert!(linux.contains(
            "if sudo -u runner mv /opt/cargo/config.toml /opt/cargo/moved.toml 2> /dev/null; then"
        ));
        assert!(linux.contains("[ \"$(stat -c '%U %a' /opt/cargo)\" = 'root 1775' ]"));
    }

    #[test]
    fn bakes_lock_down_what_system_and_root_use_and_check_it() {
        let windows = bake(Os::Windows, &toolchain(), &source(), false);
        assert!(!windows.contains("SetEnvironmentVariable"), "the machine Path is not changed");
        assert!(windows.contains("'C:\\r', '/inheritance:r', '/grant:r'"));
        assert!(windows.contains(
            "foreach ($entry in @($machinePath) + @('C:\\console', 'C:\\console\\tasks', \
             'C:\\console\\active', 'C:\\console\\runs', 'C:\\r', 'C:\\rust')) {"
        ));
        // The developer cache, the toolchain, and the cargo configuration: every entry,
        // recursively, without entering links (a link counts as unsafe).
        assert!(windows.contains(
            "foreach ($root in @($devCache, 'C:\\rust\\rustup', $cargoBin, 'C:\\rust\\cargo\\config', \
             'C:\\rust\\cargo\\config.toml', 'C:\\.cargo')) {"
        ));
        let find = windows.split("function Find-Writable([string]$Root) {").nth(1).unwrap();
        let find = find.split("\n}\n").next().unwrap();
        assert!(find.contains("if ($attributes -band [IO.FileAttributes]::ReparsePoint) { $found += \"$item (a link)\"; continue }"));
        assert!(find.contains("foreach ($child in @(Get-ChildItem -LiteralPath $item -Force)) { $queue.Enqueue($child.FullName) }"));
        assert!(windows.contains("throw ('owned or writable by console-runner or its groups: '"));
        // The groups of the batch and the desktop token (INTERACTIVE, CONSOLE LOGON, NTLM).
        for group in ["'S-1-5-3'", "'S-1-5-4'", "'S-1-2-1'", "'S-1-5-64-10'"] {
            assert!(windows.contains(group), "{group}");
        }
        // An owner can change the permissions: a runner-owned directory is unsafe.
        assert!(windows.contains(
            "if ($tokenSids -contains $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value) \
             { return $true }"
        ));
        // The check proves it can see a writable and an owned directory before it trusts a
        // clean result.
        assert!(windows.contains("if (-not (Test-Writable $cargoCache)) { throw"));
        assert!(windows.contains("if (@(Find-Writable $cargoCache).Count -eq 0) { throw"));
        assert!(windows.contains(
            "Invoke-Native \"$system\\icacls.exe\" @($owned, '/setowner', 'console-runner')"
        ));
        assert!(windows.contains("if (-not $detected) { throw"));
        // The developer cache is locked down before anything is put in it.
        let lock = windows.find("Invoke-Native \"$system\\icacls.exe\" @($devCache, '/inheritance:r', '/grant:r', '*S-1-5-18:(OI)(CI)F', '*S-1-5-32-544:(OI)(CI)F', '*S-1-5-32-545:(OI)(CI)RX')").unwrap();
        assert!(lock < windows.find("@('xtask', 'conpty')").unwrap());
        for bare in [
            "Invoke-Native 'icacls.exe'",
            "Invoke-Native 'tar.exe'",
            "Invoke-Native 'cargo'",
            "'msiexec.exe'",
        ] {
            assert!(!windows.contains(bare), "bare call {bare} in the Windows bake");
        }
        let linux = bake(Os::LinuxArm64, &toolchain(), &source(), false);
        assert!(linux.contains(&format!(
            "for dir in $(echo '{LINUX_ROOT_PATH}' | tr ':' ' ') /var/console /var/console/active \
             /opt/console-dev /opt/rustup /opt/cargo/bin; do"
        )));
        assert!(linux.contains("sudo -u runner test -w \"$probe\""));
        assert!(linux.contains("sudo -u runner test -w /opt/cargo/registry || {"));
        assert!(linux.contains("[ \"$(stat -L -c %U \"$control\")\" != root ] || {"));
        assert!(linux.contains("install -d -m 0755 -o root -g root /opt/console-dev"));
        // Whatever owners the archives recorded, the cache is root's before it is checked.
        let normalised =
            linux.find("chown -R -h root:root /opt/console-dev\nchmod -R go-w").unwrap();
        assert!(normalised < linux.find("find /opt/console-dev /opt/rustup").unwrap());
        // Every entry root's; files and directories (not links, whose mode means nothing) not
        // writable by group or others.
        assert!(linux.contains(
            "find /opt/console-dev /opt/rustup /opt/cargo/bin /opt/cargo/config /opt/cargo/config.toml \
             /opt/microsoft \\( ! -user root -o ! -group root -o \\( ! -type l -perm /022 \\) \\) -print -quit"
        ));
        // PowerShell from its pinned archive: whatever owners and modes the archive recorded, it
        // is root's and read-only for runner, and checked as such above.
        let unpacked = linux
            .find("--no-same-owner --no-same-permissions\nchown -R -h root:root /opt/microsoft\nchmod -R go-w /opt/microsoft\n")
            .unwrap();
        assert!(unpacked < linux.find("find /opt/console-dev /opt/rustup").unwrap());
        assert!(linux.contains("ln -sfn /opt/microsoft/powershell/7/pwsh /usr/local/bin/pwsh"));
    }

    #[test]
    fn bakes_build_the_pinned_libraries_as_the_user_and_check_what_they_take() {
        let linux = bake(Os::LinuxArm64, &toolchain(), &source(), false);
        no_placeholder_left(&linux);
        assert!(
            linux.contains("aws s3 cp 's3://bucket-1/bundles/bake-1.bundle' \"$dl/src.bundle\"")
        );
        assert!(linux.contains("== Console at abc1234:"));
        // The repository's code runs as runner only, in a new directory of its own.
        assert!(linux.contains("install -d -o runner -g runner -m 0700 \"$bake\""));
        let user = linux
            .find("sudo -u runner -H env RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo")
            .unwrap();
        let fetch = linux.find("/opt/cargo/bin/cargo fetch --locked\n").unwrap();
        assert!(user < fetch);
        assert!(linux.contains(
            "CARGO_TERM_COLOR=never CONSOLE_DEV_CACHE=\"$bake/stage\" bash -euo pipefail -c '"
        ));
        assert!(linux.contains(
            "/opt/cargo/bin/cargo \"$@\"' build \"$bake\" \"$dl/src.bundle\" 'xtask' 'vt' '--target' \
             'aarch64-unknown-linux-gnu' '--target' 'x86_64-unknown-linux-gnu'\n"
        ));
        assert_eq!(linux.matches("/opt/cargo/bin/cargo fetch").count(), 1);
        // Root takes plain files only, and checks each stamp.
        for target in vt_targets(Os::LinuxArm64) {
            let stamp = sha256_hex(vt_pin::stamp_text(target).as_bytes());
            assert!(
                linux.contains(&format!(
                    "install_vt 'ghostty-vt-1.0.1-{target}' '{stamp}' 'libghostty-vt.a'"
                )),
                "{target}"
            );
        }
        assert!(linux.contains("odd=$(find \"$from/lib/$lib\" \"$from/include\" \"$from/console-vt.stamp\" ! -type f ! -type d -print -quit)"));
        // No link on the way to what is taken, and cp never follows one.
        assert!(linux.contains(
            "for dir in \"$bake/stage\" \"$bake/stage/vt\" \"$from\" \"$from/lib\"; do\n    if [ -L \"$dir\" ] || [ ! -d \"$dir\" ]; then"
        ));
        assert!(linux.contains(
            "cp -P --no-preserve=all \"$from/lib/$lib\" \"$to/lib/\"\n  cp -R -P --no-preserve=all \
             \"$from/include\" \"$from/console-vt.stamp\" \"$to/\""
        ));
        assert!(linux.contains(
            "echo \"$stamp  $to/console-vt.stamp\" | sha256sum --check --strict --quiet -"
        ));
        // runner empties its build directory and resets its home; root removes only the empty
        // directory.
        assert!(
            linux.contains(
                "sudo -u runner -H find \"$bake\" -mindepth 1 -delete\nrmdir \"$bake\"\n"
            )
        );
        assert!(linux.contains(
            "sudo -u runner -H bash -c 'find \"$HOME\" -mindepth 1 -delete && cp -a /etc/skel/. \"$HOME/\"'"
        ));
        assert!(!linux.contains("rm -rf \"$bake\""));
        // GPUI's Linux dependencies are installed; the toolchain is root's before runner builds.
        assert!(
            linux.contains(&format!("--no-install-recommends {}\n", GPUI_LINUX_PACKAGES.join(" ")))
        );
        assert!(linux.find("chmod 1775 /opt/cargo").unwrap() < user);

        let windows = bake(Os::Windows, &toolchain(), &source(), false);
        no_placeholder_left(&windows);
        let build =
            windows.split("$buildScript = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(build.contains("$env:CONSOLE_DEV_CACHE = \"$bake\\stage\""));
        assert!(build.contains("Invoke-Step $cargo @('fetch', '--locked')"));
        assert!(build.contains("Invoke-Step $cargo @('xtask', 'conpty')"));
        assert!(
            build.contains(
                "Invoke-Step $cargo @('xtask', 'vt', '--target', 'x86_64-pc-windows-msvc', '--target', 'aarch64-pc-windows-msvc')"
            )
        );
        assert!(!build.lines().any(|line| line.starts_with("'@")));
        // SYSTEM runs none of it: the build is console-runner's task, in its own new directory;
        // SYSTEM's files (the bundle, the log, the status) are in a directory of SYSTEM's.
        let system_part = windows.replace(build, "");
        assert!(!system_part.contains("'xtask'") && !system_part.contains("'fetch', '--locked'"));
        assert!(windows.contains(
            "Start-RunnerTask 'console-bake-build' 'C:\\console\\tasks\\bake-build.ps1' 100"
        ));
        assert!(
            windows.contains("-User 'console-runner' -Password $password -RunLevel Limited -Force")
        );
        assert!(windows.contains("$buildLog = Open-RunFile \"$bakeFiles\\build.log\""));
        assert!(windows.contains("\"$bakeFiles\\src.bundle\""));
        assert!(windows.contains(
            "Invoke-Native \"$system\\icacls.exe\" @($bake, '/setowner', 'console-runner')"
        ));
        // SYSTEM copies plain files and directories only and checks them where it keeps them.
        let copy =
            windows.split("function Copy-Checked([string]$From, [string]$To) {").nth(1).unwrap();
        let copy = copy.split("\n}\n").next().unwrap();
        assert!(copy.contains("if ($attributes -band [IO.FileAttributes]::ReparsePoint) { throw"));
        let x64 = &console_pty::pin::X64;
        let dll = format!(
            "@('conpty\\{}\\x64\\conpty.dll', '{}')",
            console_pty::pin::VERSION,
            x64.dll_sha256
        );
        let host = format!(
            "@('conpty\\{}\\x64\\OpenConsole.exe', '{}')",
            console_pty::pin::VERSION,
            x64.host_sha256
        );
        assert!(windows.contains(&format!("foreach ($pinned in @({dll}, {host})) {{")));
        assert!(windows.contains("if ($hash -ne $pinned[1]) { throw"));
        let x64 = sha256_hex(vt_pin::stamp_text("x86_64-pc-windows-msvc").as_bytes());
        let arm64 = sha256_hex(vt_pin::stamp_text("aarch64-pc-windows-msvc").as_bytes());
        assert!(windows.contains(&format!(
            "foreach ($library in @(@('vt\\ghostty-vt-1.0.1-x86_64-pc-windows-msvc', '{x64}', 'ghostty-vt-static.lib'), \
             @('vt\\ghostty-vt-1.0.1-aarch64-pc-windows-msvc', '{arm64}', 'ghostty-vt-static.lib'))) {{"
        )));
        assert!(windows.contains(
            "foreach ($part in \"lib\\$($library[2])\", 'include', 'console-vt.stamp') {"
        ));
        assert!(
            windows.contains("if ((Get-Sha256 \"$to\\console-vt.stamp\") -ne $library[1]) { throw")
        );
        assert!(windows.contains("$devCache = 'C:\\console-dev'\n"));
        // console-runner deletes its build directory; then its profile is deleted.
        // console-runner deletes its build directory and empties its profile (links as links);
        // the profile service deletes only what is left.
        let cleanup_script =
            windows.split("$cleanupScript = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(cleanup_script.contains("& $cmd /d /c rmdir /s /q C:\\r\\bake 2>&1 | Out-Null"));
        assert!(
            cleanup_script.contains("$userProfile = [Environment]::GetFolderPath('UserProfile')")
        );
        assert!(cleanup_script.contains(
            "if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { & $cmd /d /c rmdir /q $entry.FullName"
        ));
        assert!(windows.contains("$profileLeft = Open-RunFile \"$bakeFiles\\profile-left.txt\""));
        // The directories on the way to what SYSTEM copies are real ones.
        assert!(windows.contains(
            "  Assert-PlainDirectories 'C:\\r' \"bake\\stage\\$($pinned[0])\"\n  Copy-Checked"
        ));
        assert!(windows.contains("    Assert-PlainDirectories 'C:\\r' \"bake\\stage\\$($library[0])\\$part\"\n    Copy-Checked"));
        let cleanup =
            windows.find("Invoke-RunnerScript 'console-bake-cleanup' $cleanupScript 15").unwrap();
        let settings = windows.find("Invoke-RunnerScript 'console-runner-settings'").unwrap();
        assert!(cleanup < settings);
        // The cache is read-only for the user before anything is put in it.
        let lock = windows
            .find("Invoke-Native \"$system\\icacls.exe\" @($devCache, '/inheritance:r'")
            .unwrap();
        assert!(lock < windows.find("Copy-Checked (Join-Path $stage $pinned[0]) $to").unwrap());
    }

    #[test]
    fn several_rows_and_a_single_row_stay_arrays_of_arrays_in_powershell() {
        let one = vec![vec!["a".to_string(), "b'c".to_string()]];
        assert_eq!(ps_array_of_arrays(&one), "@(,@('a', 'b''c'))");
        let two = vec![vec!["a".to_string()], vec!["b".to_string()]];
        assert_eq!(ps_array_of_arrays(&two), "@(@('a'), @('b'))");
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn the_windows_image_gives_console_runner_the_input_methods_and_a_desktop_for_gui_tests() {
        let windows = bake(Os::Windows, &toolchain(), &source(), false);
        // Each input method must be registered in the system, then it goes into the user's list.
        assert!(
            windows
                .contains("$key = 'HKLM:\\SOFTWARE\\Microsoft\\CTF\\TIP\\' + $id.Substring(0, 38)")
        );
        assert!(
            windows
                .contains("'HKLM:\\SYSTEM\\CurrentControlSet\\Control\\Keyboard Layouts\\' + $id")
        );
        let settings =
            windows.split("$settingsScript = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(settings.contains("$languages = New-WinUserLanguageList -Language 'en-US'"));
        assert!(settings.contains("Set-WinUserLanguageList -LanguageList $languages -Force"));
        for (tag, tip) in INPUT_METHODS {
            assert!(settings.contains(&format!("@('{tag}', '{tip}')")), "{tag}");
        }
        assert!(windows.contains(
            "throw \"console-runner does not have the input method $($pair[1]) ($($pair[0]))\""
        ));
        assert!(settings.contains("-Name 'ScreenSaveActive' -Value '0'"));
        assert!(settings.contains("-Name 'ForegroundLockTimeout' -Value 0 -Type DWord"));
        assert!(settings.contains("-Name 'DelegationConsole' -Value $conhost"));
        assert!(settings.contains("-Name 'DelegationTerminal' -Value $conhost"));
        assert!(windows.contains("@('/change', 'monitor-timeout-ac', '0')"));
        assert!(windows.contains("-Name 'ShutdownReasonOn' -Value 0 -Type DWord"));
        // What a run may not do is tried by console-runner and checked by SYSTEM; the reports
        // are run files SYSTEM reads through its handle.
        let check =
            windows.split("$checkScript = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        for line in [
            "run file: append allowed",
            "run file: delete refused",
            "run file: rename refused",
            "run file: permission change refused",
            "run directory: permission change refused",
            "run directory: create refused",
        ] {
            assert!(windows.contains(&format!("Test-Report '{line}'")), "{line}");
        }
        assert!(check.contains("$runFile = 'C:\\console\\check\\job.log'"));
        assert!(windows.contains("$reportFile = Open-RunFile \"$checkFiles\\report.txt\""));
        assert!(windows.contains("$bytes = Read-RunFile $reportFile $script:reportAt"));
        assert!(!windows.contains("Get-Content -Path \"$checkDir"));
        assert!(check.contains("Note \"logon environment: USERPROFILE=$env:USERPROFILE"));
    }

    #[test]
    fn input_methods_are_pairs_of_a_language_and_a_windows_input_method() {
        assert_eq!(INPUT_METHODS.len(), 6);
        for (tag, tip) in INPUT_METHODS {
            let (lang, id) = tip.split_once(':').unwrap();
            assert_eq!(lang.len(), 4, "{tag}");
            assert!(id.len() == 8 || (id.len() == 76 && id.starts_with('{')), "{tag}: {id}");
        }
        assert_eq!(ps_pairs(&[("a", "b'c"), ("d", "e")]), "@(@('a', 'b''c'), @('d', 'e'))");
    }

    #[test]
    fn the_windows_job_runs_as_system_only_with_as_system() {
        let script = windows_job(true, &["check"]);
        assert!(script.contains("$asSystem = $true\n"));
        assert!(script.contains("$env:SCCACHE_SERVER_PORT = '4227'"));
    }

    #[test]
    fn windows_cargo_arguments_appear_once_as_single_quoted_strings() {
        // Double quotes are refused on Windows (check_args); every other argument travels.
        let nasty: Vec<&str> = NASTY.iter().copied().filter(|a| !a.contains('"')).collect();
        assert!(check_args(Os::Windows, &args(&nasty)).is_ok());
        assert!(
            check_args(Os::Windows, &args(&["--config", "build.rustflags=[\"-Dwarnings\"]"]))
                .is_err()
        );
        let script = windows_job(false, &nasty);
        let line = script.lines().find(|l| l.starts_with("  $cargoArgs = ")).unwrap();
        let array = line.trim_start().strip_prefix("$cargoArgs = ").unwrap();
        assert_eq!(parse_ps_array(array), nasty);
        assert_eq!(script.matches("$cargoArgs = @(").count(), 1);
        assert!(script.contains("$log.WriteLine(\"== cargo $($cargoArgs -join ' ')\")"));
        assert!(
            script.contains("$code = Invoke-Logged 'C:\\rust\\cargo\\bin\\cargo.exe' $cargoArgs")
        );
    }

    #[test]
    fn cargo_arguments_cannot_end_the_windows_here_string() {
        let script = windows_job(false, &["'@", "x\u{2019}@"]);
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(body.contains("@('''@', 'x\u{2019}\u{2019}@')"));
        assert!(!body.lines().any(|line| line.starts_with("'@")));
    }

    #[test]
    fn bakes_pin_every_download_and_install_the_toolchain_and_the_user() {
        for os in Os::ALL {
            let script = bake(os, &toolchain(), &source(), false);
            no_placeholder_left(&script);
            let pins = pins::for_os(os);
            let mut all =
                vec![pins.aws_cli, pins.rustup_init, pins.nextest, pins.deny, pins.sccache];
            all.extend(pins.windows.iter().flat_map(pins::WindowsPins::all));
            for d in all {
                assert!(script.contains(d.url), "{os:?}: {}", d.url);
                assert!(script.contains(d.sha256), "{os:?}: {}", d.name);
            }
            assert!(script.contains("1.97.1"));
            assert!(script.contains("rustfmt,clippy"));
            assert!(script.contains("aarch64-apple-darwin"));
        }
        let windows = bake(Os::Windows, &toolchain(), &source(), false);
        assert!(windows.contains("'--add', 'Microsoft.VisualStudio.Component.VC.Tools.ARM64'"));
        assert!(windows.contains("EC2Launch.exe\" @('reset', '-c')"));
        assert!(windows.contains("New-LocalUser -Name 'console-runner'"));
        assert!(windows.contains("throw 'console-runner must not be an administrator'"));
        assert!(windows.contains("SeBatchLogonRight = *$sid"));
        assert!(windows.contains("throw 'console-runner does not run at Medium integrity'"));
        let linux = bake(Os::LinuxArm64, &toolchain(), &source(), false);
        assert!(linux.contains("gcc-x86-64-linux-gnu"));
        assert!(
            linux.contains("[target.x86_64-unknown-linux-gnu]\nlinker = \"x86_64-linux-gnu-gcc\"")
        );
        assert!(linux.contains("useradd --create-home --shell /bin/bash runner"));
        for grant in ["usermod", "--groups", "-G ", "sudoers", "NOPASSWD"] {
            assert!(!linux.contains(grant), "runner gets no sudo rights: {grant}");
        }
    }

    #[test]
    fn the_windows_image_has_the_scenario_tools_checked_as_system_and_as_the_runner() {
        let script = bake(Os::Windows, &toolchain(), &source(), false);
        let pins::WindowsPins { neovim, python, .. } = pins::for_os(Os::Windows).windows.unwrap();
        // Installed by SYSTEM from the pinned downloads; Neovim and Python on the machine Path.
        assert!(script.contains(&format!(
            "Get-Pinned '{}' '{}' \"$dl\\nvim.zip\"",
            neovim.url, neovim.sha256
        )));
        assert!(script.contains(&format!(
            "Get-Pinned '{}' '{}' \"$dl\\python.exe\"",
            python.url, python.sha256
        )));
        assert!(script.contains("Copy-Item -LiteralPath \"$dl\\nvim-win64\" -Destination 'C:\\Program Files\\Neovim' -Recurse"));
        assert!(script.contains("Add-MachinePath 'C:\\Program Files\\Neovim\\bin'"));
        assert!(script.contains("[Microsoft.Win32.RegistryValueKind]::ExpandString"));
        assert!(script.contains("Install-Package \"$dl\\python.exe\" @('/quiet', 'InstallAllUsers=1', 'PrependPath=1', 'Include_launcher=0'"));
        // Each one's version, as SYSTEM by full path ...
        assert!(script.contains(&format!(
            "Assert-Version 'C:\\Program Files\\Neovim\\bin\\nvim.exe' 'NVIM v{}'",
            neovim.version
        )));
        assert!(script.contains(&format!(
            "Assert-Version 'C:\\Program Files\\Python314\\python.exe' 'Python {}'",
            python.version
        )));
        assert!(
            script.contains("Invoke-Native 'C:\\Program Files\\Git\\bin\\bash.exe' @('--version')")
        );
        // ... and as console-runner, by name on the machine Path (Git Bash at its location).
        let check = here_string(&script, "checkScript");
        assert!(
            check.contains("$env:Path = [Environment]::GetEnvironmentVariable('Path', 'Machine')")
        );
        assert!(check.contains(
            "@(@('nvim', 'nvim'), @('python', 'python'), @('bash', 'C:\\Program Files\\Git\\bin\\bash.exe'))"
        ));
        assert!(script.contains(&format!("Test-Report 'tool nvim: NVIM v{}'", neovim.version)));
        assert!(script.contains(&format!("Test-Report 'tool python: Python {}'", python.version)));
        assert!(script.contains(
            "if (-not ($report -like 'tool bash: GNU bash, version *')) { throw 'console-runner cannot run Git Bash' }"
        ));
        // The machine Path's entries, the new ones included, are checked for writability.
        let installs = script.find("Add-MachinePath 'C:\\Program Files\\Neovim\\bin'").unwrap();
        let path_check = script
            .find("$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')")
            .unwrap();
        assert!(installs < path_check);
    }

    #[test]
    fn hydration_reads_only_checked_trees_at_boot_in_the_background_as_system() {
        let trees = hydrate_trees();
        // What a shell starts first, then the toolchain, Git, Neovim, Python, and last the
        // largest and least used tree (the other Windows PowerShell modules).
        assert_eq!(trees[0], r"%SystemRoot%\System32\WindowsPowerShell");
        assert_eq!(trees[2], r"C:\Program Files\WindowsPowerShell\Modules\PSReadLine");
        assert_eq!(trees[3], r"C:\Program Files\PowerShell");
        assert_eq!(trees.last().unwrap(), r"C:\Program Files\WindowsPowerShell");
        for tree in [
            r"C:\rust\rustup",
            r"C:\rust\cargo\bin",
            r"C:\Program Files\Git",
            r"C:\Program Files\Neovim",
            r"C:\Program Files\Python314",
        ] {
            assert!(trees.iter().any(|t| t == tree), "{tree}");
        }
        // Never what console-runner can write: not its cargo caches, not the runs, not profiles.
        for tree in &trees {
            assert!(!tree.starts_with(r"C:\r") || tree.starts_with(r"C:\rust\"), "{tree}");
            assert!(
                !tree.contains(r"C:\rust\cargo\registry") && !tree.contains(r"C:\rust\cargo\git")
            );
            assert!(!tree.contains(r"C:\Users"), "{tree}");
        }
        let script = bake(Os::Windows, &toolchain(), &source(), false);
        no_placeholder_left(&script);
        // Each tree is checked entry by entry and left out if console-runner could write in it.
        let section = script.split("== hydration at boot").nth(1).unwrap();
        let section = section.split("== console-runner: no process").next().unwrap();
        assert!(section.contains("$found = @(Find-Writable $path)"));
        assert!(section.contains("if ($found.Count -gt 0) { Write-Output (\"not hydrated:"));
        assert!(section.contains(&format!("foreach ($tree in {}) {{", ps_array(&trees))));
        // A SYSTEM task at every startup, below-normal priority, its script in C:\console.
        assert!(section.contains("New-ScheduledTaskTrigger -AtStartup"));
        assert!(section.contains("-User 'SYSTEM' -RunLevel Highest"));
        assert!(section.contains("-Priority 7"));
        assert!(section.contains("Set-Content -LiteralPath 'C:\\console\\hydrate.ps1'"));
        // Run once in the bake as a check; its log must end with done and hold no error.
        assert!(section.contains("Start-ScheduledTask -TaskName 'console-hydrate'"));
        assert!(section.contains("if (-not ($hydrateLog -match '^done: ')) { throw"));
        // The hydration only reads: files opened for reading, links skipped, its log the only
        // file it writes.
        let body = here_string(&script, "hydrateBody");
        let readers = [("HYDRATE_READERS", HYDRATE_READERS.to_string())];
        assert_eq!(body.trim_end(), fill(HYDRATE, &readers).trim_end());
        assert!(body.contains(&format!("CreateRunspacePool(1, {HYDRATE_READERS})")));
        assert!(HYDRATE.contains("[IO.FileAccess]::Read, [IO.FileShare]'ReadWrite, Delete'"));
        assert!(
            HYDRATE
                .contains("if ($attributes -band [IO.FileAttributes]::ReparsePoint) { continue }")
        );
        assert_eq!(HYDRATE.matches("FileStream(").count(), 1);
        let writes: Vec<&str> = HYDRATE
            .lines()
            .filter(|l| l.contains("WriteAllText") || l.contains("AppendAllText"))
            .collect();
        assert!(writes.iter().all(|l| l.contains("($log,")), "{writes:?}");
        for verb in [
            "Remove-Item",
            "Set-Content",
            "Copy-Item",
            "Move-Item",
            "icacls",
            "New-Item",
            "Delete(",
        ] {
            assert!(!HYDRATE.contains(verb), "{verb}");
        }
        // No job waits for it.
        for job in [windows_job(false, &["check"]), desktop_job()] {
            assert!(!job.contains("hydrate"));
        }
    }

    #[test]
    fn no_script_overrides_the_execution_policy_or_encodes_itself() {
        let cargo = args(&["check"]);
        let driver = GpuDriver { url: "s3://b/k", region: "r", size: 1, sha256: "ab" };
        let mut scripts = vec![
            desktop_probe(),
            desktop_job(),
            trial::job(&trial::TrialJob { run_id: "r", bucket: "b", timeout_minutes: 90 }),
            read_kept("r"),
            session_job(Os::Windows, Some(Desktop::Windows), false, true),
            session_job(Os::LinuxArm64, Some(Desktop::Sway), true, false),
            bake(Os::Windows, &toolchain(), &source(), true),
            bake_wsl_finish(),
            bake_wsl_restarted(),
            user_data(Os::Windows, true, Some(&driver)),
        ];
        for os in Os::ALL {
            scripts.push(user_data(os, false, None));
            scripts.push(user_data(os, true, None));
            scripts.push(bake(os, &toolchain(), &source(), false));
            for as_system in [false, true] {
                for scratch_gib in [None, Some(20)] {
                    scripts.push(job(&Job {
                        os,
                        run_id: "r",
                        bucket: "b",
                        region: "x",
                        program: Program::Cargo,
                        cargo_args: &cargo,
                        prepare: &[],
                        as_system,
                        desktop: None,
                        user_manager: false,
                        wsl: false,
                        timeout_minutes: 60,
                        scratch_gib,
                    }));
                }
            }
        }
        for script in scripts {
            let lower = script.to_ascii_lowercase();
            assert!(!lower.contains("executionpolicy"));
            assert!(!lower.contains("encodedcommand"));
            assert!(!lower.contains("frombase64"));
        }
    }

    fn direct_job(os: Os, cargo: &[&str], prepare: &[&str]) -> String {
        job(&Job {
            os,
            run_id: "r2",
            bucket: "b",
            region: "eu-north-1",
            program: Program::Nextest,
            cargo_args: &args(cargo),
            prepare: &args(prepare),
            as_system: false,
            desktop: None,
            user_manager: false,
            wsl: false,
            timeout_minutes: 30,
            scratch_gib: None,
        })
    }

    #[test]
    fn a_direct_linux_job_runs_cargo_nextest_after_its_cargo_command() {
        let script = direct_job(Os::LinuxArm64, &["nextest", "run", "-p", "x"], &["xtask", "vt"]);
        no_placeholder_left(&script);
        assert!(script.contains("\ncargo_args=('nextest' 'run' '-p' 'x')\n"));
        assert!(script.contains("\nprepare_args=('xtask' 'vt')\n"));
        assert!(script.contains("\necho \"== cargo-nextest ${cargo_args[*]}\"\n"));
        // In the run's session (empty unless --desktop): the prepare command is not.
        assert!(script.contains(
            " timeout -k 60 \"$(left)\" \"${session[@]}\" /opt/cargo/bin/cargo-nextest \"${cargo_args[@]}\""
        ));
        assert!(
            script
                .contains(" timeout -k 60 \"$(left)\" /opt/cargo/bin/cargo \"${prepare_args[@]}\"")
        );
        // A failed command before it ends the job with its status; nextest never runs then.
        let prepare = script.find("/opt/cargo/bin/cargo \"${prepare_args[@]}\"").unwrap();
        let nextest = script.find("/opt/cargo/bin/cargo-nextest \"${cargo_args[@]}\"").unwrap();
        let between = &script[prepare..nextest];
        assert!(between.contains(
            "if [ \"$code\" -ne 0 ]; then echo \"== cargo exited with $code\"; exit \"$code\"; fi"
        ));
        // Both run as the standard user.
        assert_eq!(script.matches("\"${as_user[@]}\" \"${build_env[@]}\" timeout").count(), 2);
    }

    #[test]
    fn a_direct_windows_job_runs_cargo_nextest_after_its_cargo_command() {
        let script = direct_job(Os::Windows, &["nextest", "run", "-p", "x"], &["xtask", "vt"]);
        no_placeholder_left(&script);
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(body.contains("$cargoArgs = @('nextest', 'run', '-p', 'x')"));
        assert!(body.contains("$prepareArgs = @('xtask', 'vt')"));
        assert!(body.contains("$code = Invoke-Logged $cargo $prepareArgs"));
        assert!(body.contains("if ($code -ne 0) { throw \"cargo exited with $code\" }"));
        assert!(body.contains("$log.WriteLine(\"== cargo-nextest $($cargoArgs -join ' ')\")"));
        assert!(body.contains(
            "$code = Invoke-Logged 'C:\\rust\\cargo\\bin\\cargo-nextest.exe' $cargoArgs"
        ));
        assert!(!body.lines().any(|line| line.starts_with("'@")));
        // Without a command before it the array is empty and the step is skipped.
        let plain = direct_job(Os::Windows, &["nextest", "run"], &[]);
        assert!(plain.contains("$prepareArgs = @()\n"));
        assert!(plain.contains("if ($prepareArgs.Count -gt 0) {"));
    }

    #[test]
    fn the_arguments_of_the_command_before_nextest_are_quoted_like_the_others() {
        let script = direct_job(Os::LinuxArm64, &["nextest", "run"], NASTY);
        let line = script.lines().find(|l| l.starts_with("prepare_args=(")).unwrap();
        let inner = line.strip_prefix("prepare_args=(").unwrap().strip_suffix(')').unwrap();
        assert_eq!(parse_sh_words(inner), NASTY);
        let nasty: Vec<&str> = NASTY.iter().copied().filter(|a| !a.contains('"')).collect();
        let script = direct_job(Os::Windows, &["nextest", "run"], &nasty);
        let line = script.lines().find(|l| l.starts_with("  $prepareArgs = ")).unwrap();
        let array = line.trim_start().strip_prefix("$prepareArgs = ").unwrap();
        assert_eq!(parse_ps_array(array), nasty);
    }
}
