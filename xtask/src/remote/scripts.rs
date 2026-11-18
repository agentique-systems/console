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
//! | working directory of a run | [`LINUX_WORK`] | [`WINDOWS_WORK`] |
//! | Rust | `/opt/rustup`, `/opt/cargo` | `C:\rust\rustup`, `C:\rust\cargo` |
//! | developer cache (`CONSOLE_DEV_CACHE`) | [`LINUX_DEV_CACHE`] | [`WINDOWS_DEV_CACHE`] |
//!
//! A builder runs one command at a time (its lease, see `lease.rs`). The working directory is
//! the same path in every run, so `sccache` (whose Rust cache keys include absolute paths) hits
//! across runs.
//!
//! # What an image holds besides the tools
//!
//! The bake clones the checkout's `HEAD` (a bundle, as for a run) and, as the builder's
//! standard user, runs `cargo fetch --locked` (the dependency cache, in `CARGO_HOME`) and, with
//! `CONSOLE_DEV_CACHE` set to a staging directory, `cargo xtask conpty` (Windows: the pinned
//! ConPTY pair) and `cargo xtask vt` for the targets of [`vt_targets`] (libghostty-vt, built
//! exactly as on a developer's PC). Root and SYSTEM run no code of the repository. Once no
//! process of the user is left, root/SYSTEM copies what the build made, plain files and
//! directories only (a link fails the bake), into the image's developer cache and checks it
//! there: the ConPTY pair against its SHA-256 pins (`console_pty::pin`), each library's stamp
//! against the stamp of the pinned inputs (`vt_pin::stamp_text`). A library is built, not
//! downloaded, so it has no hash of its own to check; its stamp names what it was built from,
//! and the bake builder runs nothing else.
//!
//! Every job sets `CONSOLE_DEV_CACHE` to that cache, so the tests and the `console-terminal`
//! build script find both where they look on a developer's PC; no run builds the library. The
//! cache belongs to root/SYSTEM and is read-only for the build user. Windows jobs also set
//! `CONSOLE_REQUIRE_PINNED_CONPTY=1` (the image has the pair, so a pinned test that would skip
//! fails instead), and `--direct-nextest` jobs set `CONSOLE_REQUIRE_DETACHMENT=1`. The Linux
//! images also carry GPUI's build dependencies ([`GPUI_LINUX_PACKAGES`]); the Windows image
//! carries the input methods and keyboard layouts of [`INPUT_METHODS`] in the standard user's
//! language list (the IMEs are part of Windows Server; nothing is downloaded for them).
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
//! # What the user's builds cannot touch
//!
//! The user's builds write to their run's directories, their own profile, and the caches cargo
//! keeps in `CARGO_HOME` (`/opt/cargo`, `C:\rust\cargo`). Nothing that root or SYSTEM runs or
//! finds by name is among them:
//!
//! - Root's part of a Linux job and the guard use the fixed [`LINUX_ROOT_PATH`];
//!   `/opt/cargo/bin` is only in the PATH of the user's command.
//! - The SYSTEM part of a Windows job, the guard, and the bake call every program by its full
//!   path under `%SystemRoot%\System32` (or `Program Files`) and set a fixed system `Path`;
//!   `C:\rust\cargo\bin` is never on the machine Path.
//! - `C:\console` (guard, task scripts, markers) and `C:\r` have no inherited permissions:
//!   SYSTEM and Administrators full control, Users read and execute. Each run grants
//!   `console-runner` Modify on its own working and output directories only.
//! - Each image bake fails if any directory on root's PATH, `/var/console`,
//!   `/var/console/active`, `/opt/rustup`, or `/opt/cargo/bin`, or on the Windows machine Path,
//!   or `C:\console`, `C:\console\tasks`, `C:\console\active`, `C:\r`, or `C:\rust`, is owned
//!   or writable by the runner or one of its token's groups (an owner can always change the
//!   permissions; a missing directory counts as writable when its nearest existing parent is),
//!   and if any entry of the developer cache, the toolchain (`rustup`, `cargo\bin`), the cargo
//!   configuration files, or `C:\.cargo` is (every entry, recursively; a link counts as unsafe).
//!   Positive controls show that the checks see a writable and a runner-owned directory.
//! - The build's results (JUnit, benchmark JSON) are collected and uploaded by the user's own
//!   process. Root and SYSTEM upload nothing the user wrote: Linux root uploads only its own
//!   output directory. Windows SYSTEM reads exactly two files of a run, `job.log` and
//!   `exit-code`, which it creates itself in the run's output directory before the runner gets
//!   any access, and reads through handles it opened then and keeps open: the runner may read,
//!   write, and append them, but cannot delete, rename, re-permission, or own them, nor change
//!   the output directory's permissions (SYSTEM owns it; the runner owns only the working
//!   directory, because git refuses a repository the user does not own). Uploads use
//!   `--no-follow-symlinks`.
//! - No process of the user runs while root or SYSTEM deletes a run's directories: before every
//!   cleanup (at the start and at the end of each run, and in the bake) the user's crontab
//!   (Linux) or scheduled tasks (Windows) are removed and every process of the user is killed,
//!   round after round, until none is left; after 30 rounds the job fails ([`SH_STOP_RUNNER`],
//!   [`PS_STOP_RUNNER`]). Trees are then deleted without following links: `rm -rf` (Linux), and
//!   on Windows [`PS_REMOVE_TREE`], which deletes a link (also a run's directory turned into a
//!   junction) as a link and takes back, without following links, what a run locked SYSTEM out
//!   of. Each Windows bake checks this, and the run files' protections, against a run that
//!   tries to break them.
//!
//! # What one run leaves for the next
//!
//! A Windows builder takes run after run (Linux builders serve one run). A run cannot change
//! what a later run executes, or the configuration that later run's cargo and git read:
//!
//! - No process of a run survives it (above).
//! - The toolchain: `rustup` and `cargo\bin` belong to root/SYSTEM and are read-only for the
//!   user; so are the cargo configuration files of `CARGO_HOME`, which the image holds (empty
//!   on Windows) so that the user cannot create them, and `C:\.cargo` (the one directory above
//!   the Windows working directory where the user could create a cargo configuration). The user
//!   may add entries to `CARGO_HOME` (cargo's caches and lock files) but not replace or delete
//!   what is there: the Linux directory is sticky, the Windows one gives the user no right to
//!   delete what it did not make.
//! - The environment (Windows): the job's script replaces its whole environment with one that
//!   SYSTEM makes for each run from the machine's variables, the system folders, and the user's
//!   profile path, so nothing of the user's saved variables (`HKCU\Environment`) or of its
//!   volatile environment reaches the build; git reads an empty global configuration of
//!   SYSTEM's; PowerShell runs with `-NoProfile`.
//! - Desktop builders: the user is logged off before and after each run (Winlogon, with
//!   `ForceAutoLogon`, logs it on again into a fresh session), which ends every process of its
//!   session.
//!
//! What persists on purpose: the cargo registry and git caches (sources cargo extracted from
//! checked downloads, which a run could edit), the shared `sccache` cache in S3 (which every
//! builder writes with the same role), and the user's profile directory (on a desktop builder
//! also what it starts at logon). A run can therefore change what a later run compiles from those
//! caches or what its own tools read from the profile. That is accepted: every run comes from
//! this project's own checkouts and agents, and each could write the shared compiler cache from
//! any builder anyway; the protections above keep runs from disturbing one another by accident
//! and keep root, SYSTEM, the image, and the toolchain out of a run's reach.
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
//! the user is killed. The builder is disposable like every builder: no inbound access, the
//! guard, and only desktop runs, one at a time. The image gives the user a desktop fit for GUI
//! tests: no screen saver (it would lock the session), `ForegroundLockTimeout` 0 (a window may
//! take the foreground without user input), the display never turns off. A desktop job saves a
//! screenshot of the desktop every [`SCREENSHOT_EVERY_SECS`] seconds when it changed, at most
//! [`SCREENSHOT_MAX`], in `screenshots/` of the results.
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

/// The working directory of a run on a Linux builder (the same in every run, for sccache).
pub const LINUX_WORK: &str = "/var/console/work";

/// The working directory of a run on a Windows builder (the same in every run, for sccache).
pub const WINDOWS_WORK: &str = r"C:\r\work";

/// The libghostty-vt builds an image carries (spec §13.5 targets the builder compiles for).
pub fn vt_targets(os: Os) -> &'static [&'static str] {
    match os {
        Os::LinuxArm64 | Os::LinuxX64 => &["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"],
        Os::Windows => &["x86_64-pc-windows-msvc"],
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

/// A desktop job saves a screenshot of the desktop this often (seconds), when it changed.
pub const SCREENSHOT_EVERY_SECS: u32 = 5;

/// The most screenshots one desktop job saves.
pub const SCREENSHOT_MAX: u32 = 100;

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
            Os::Windows => ("x86_64-pc-windows-msvc", &["aarch64-pc-windows-msvc"]),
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

/// User data: installs the guard (see "Self-destruct" in the module documentation) and, for a
/// Windows desktop builder (`desktop`), sets up the auto-logon and restarts once (see "Desktop
/// builders"). It holds no instance-specific value, so an image baked from a builder carries a
/// guard that is correct for every instance launched from it. Linux has no desktop builders.
pub fn user_data(os: Os, desktop: bool) -> String {
    let desktop_setup = if desktop && os.is_windows() {
        fill(WINDOWS_DESKTOP_SETUP, &[("NEW_PASSWORD", PS_NEW_PASSWORD.to_string())])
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
    /// Windows: run in the standard user's desktop session (a desktop builder's interactive
    /// task) and save screenshots of the desktop.
    pub desktop: bool,
    /// The command timeout; on Windows also the limit of the user's scheduled task.
    pub timeout_minutes: u32,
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
    if job.os.is_windows() {
        let common = [
            ("RUN", ps_quote(job.run_id)),
            ("WORK", ps_quote(WINDOWS_WORK)),
            ("OUT", ps_quote(&format!(r"C:\r\out-{}", job.run_id))),
            ("DESKTOP", ps_bool(job.desktop)),
        ];
        let mut body_values = common.to_vec();
        body_values.extend([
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
            ("EXPLICIT_ENV", ps_bool(!job.as_system)),
        ]);
        let mut values = common.to_vec();
        values.extend([
            ("AS_SYSTEM", ps_bool(job.as_system)),
            ("TIMEOUT_MIN", job.timeout_minutes.to_string()),
            ("REMOVE_TREE", PS_REMOVE_TREE.to_string()),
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
        let values = [
            ("RUN", sh_quote(job.run_id)),
            ("BUCKET", sh_quote(job.bucket)),
            ("REGION", sh_quote(job.region)),
            ("CACHE_PREFIX", sh_quote(&cache_prefix)),
            ("SCCACHE_PORT", sccache_port.to_string()),
            ("WORK", sh_quote(LINUX_WORK)),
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
/// what the user's builds can touch, and leaves the instance ready for `create-image`.
pub fn bake(os: Os, toolchain: &Toolchain, source: &Source<'_>) -> String {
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
        Some([git, pwsh, vs]) => {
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
                ("RUSTUP_ARGS", ps_array(&rustup)),
                ("BUNDLE_URL", ps_quote(&format!("s3://{}/{}", source.bucket, source.bundle))),
                ("REGION", ps_quote(source.region)),
                ("DEV_CACHE", ps_quote(WINDOWS_DEV_CACHE)),
                ("VT_ARGS", ps_array(&vt_args)),
                ("CONPTY_FILES", ps_pairs(&conpty_pairs)),
                ("VT_LIBRARIES", ps_array_of_arrays(&vt_rows)),
                ("INPUT_METHODS", ps_pairs(INPUT_METHODS)),
                ("REMOVE_TREE", PS_REMOVE_TREE.to_string()),
                ("STOP_RUNNER", PS_STOP_RUNNER.to_string()),
                ("RUN_FILE", PS_RUN_FILE.to_string()),
                ("NEW_PASSWORD", PS_NEW_PASSWORD.to_string()),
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
            values.extend([
                ("ROOT_PATH", LINUX_ROOT_PATH.to_string()),
                ("CROSS_PACKAGES", cross_packages.to_string()),
                ("CROSS_GCC", cross_gcc.to_string()),
                ("CROSS_TARGET", cross_target.to_string()),
                ("GPUI_PACKAGES", GPUI_LINUX_PACKAGES.join(" ")),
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

/// PowerShell, SYSTEM (needs `$system`): deletes a tree a run made, without following links,
/// even when the run locked SYSTEM out of parts of it. Called only while no process of
/// `console-runner` runs ([`PS_STOP_RUNNER`]), so nothing changes the tree meanwhile.
const PS_REMOVE_TREE: &str = r##"function Remove-Tree([string]$Path) {
  # A link is never entered: cmd's rmdir deletes junctions and symbolic links as links, takeown
  # given a link acts on the link, and every icacls call has /l (act on a link itself, never on
  # its target). $Path itself may be a link (a run can turn its own working directory into a
  # junction): it is then deleted as a link. What rmdir leaves behind of a real tree (a run can
  # lock SYSTEM out of its own files) is taken back directory by directory, from the top down:
  # each directory gets Administrators as owner and an explicit full-control entry for SYSTEM,
  # which lets rmdir list it and delete the files in it whatever their own permissions say, and
  # is entered only if it is a real directory when checked right after that; each link in it
  # gets the same on the link object, because removing a directory entry needs rights on the
  # entry itself. What these programs print on standard error is expected and must not end the
  # caller (Windows PowerShell makes redirected standard error a terminating error under
  # 'Stop').
  $ErrorActionPreference = 'Continue'
  $isLink = [IO.FileAttributes]::ReparsePoint
  function Get-EntryAttributes([string]$Entry) {
    # The entry's own attributes (a link's, not its target's); $null when there is none.
    try { return [IO.File]::GetAttributes($Entry) } catch { return $null }
  }
  function Grant-Entry([string]$Entry) {
    & "$system\takeown.exe" /f $Entry /a 2>&1 | Out-Null
    & "$system\icacls.exe" $Entry /grant '*S-1-5-18:F' /l /c /q 2>&1 | Out-Null
  }
  $attributes = Get-EntryAttributes $Path
  if ($null -eq $attributes) { return }
  if ($attributes -band $isLink) {
    & "$system\cmd.exe" /d /c rmdir /q $Path 2>&1 | Out-Null
    if ($null -ne (Get-EntryAttributes $Path)) {
      Grant-Entry $Path
      & "$system\cmd.exe" /d /c rmdir /q $Path 2>&1 | Out-Null
    }
  } else {
    & "$system\cmd.exe" /d /c rmdir /s /q $Path 2>&1 | Out-Null
    if ($null -ne (Get-EntryAttributes $Path)) {
      $queue = New-Object 'System.Collections.Generic.Queue[string]'
      $queue.Enqueue($Path)
      $taken = 0
      while ($queue.Count -gt 0 -and $taken -lt 1000) {
        $dir = $queue.Dequeue()
        $taken++
        Grant-Entry $dir
        $attributes = Get-EntryAttributes $dir
        if (($null -eq $attributes) -or ($attributes -band $isLink)) { continue }
        foreach ($entry in @(Get-ChildItem -LiteralPath $dir -Force -Directory -ErrorAction SilentlyContinue)) {
          if ($entry.Attributes -band $isLink) {
            Grant-Entry $entry.FullName
          } else {
            $queue.Enqueue($entry.FullName)
          }
        }
      }
      & "$system\cmd.exe" /d /c rmdir /s /q $Path 2>&1 | Out-Null
    }
  }
  if ($null -ne (Get-EntryAttributes $Path)) { Write-Output "warning: $Path could not be deleted" }
}"##;

/// PowerShell, SYSTEM: ends every process of `console-runner` before SYSTEM touches a run's
/// directories (see "What the user's builds cannot touch").
const PS_STOP_RUNNER: &str = r##"function Stop-Runner([int]$KeepSession = -1, [datetime]$Since = [datetime]::MaxValue) {
  # No process of console-runner may run while SYSTEM works on a run's directories (it could
  # replace a directory with a link meanwhile), and none survives into the next run. The
  # user's own scheduled tasks go first (they could start new processes); then every process of
  # the account is killed, round after round, until none is left; after 30 rounds this fails.
  # On a desktop builder the session Winlogon opened after the logoff is kept ($KeepSession,
  # processes started after $Since; see Reset-Desktop).
  $ErrorActionPreference = 'Continue'
  $sid = (Get-LocalUser -Name 'console-runner').SID.Value
  foreach ($task in @(Get-ScheduledTask -ErrorAction SilentlyContinue | Where-Object { ($_.Principal.UserId -match '(^|\\)console-runner$') -or ($_.Principal.UserId -eq $sid) })) {
    Unregister-ScheduledTask -TaskName $task.TaskName -TaskPath $task.TaskPath -Confirm:$false -ErrorAction SilentlyContinue
  }
  $left = @()
  for ($round = 0; $round -lt 30; $round++) {
    $left = @(Get-Process -IncludeUserName -ErrorAction SilentlyContinue | Where-Object { $_.UserName -like '*\console-runner' -and -not ($_.SessionId -eq $KeepSession -and $_.StartTime -ge $Since) })
    if ($left.Count -eq 0) { return }
    foreach ($process in $left) { try { $process.Kill() } catch { } }
    Start-Sleep -Milliseconds 500
  }
  throw ('processes of console-runner still run: ' + (($left | ForEach-Object { '{0} ({1})' -f $_.ProcessName, $_.Id }) -join ', '))
}"##;

/// Bash, root: ends every process of `runner` before root deletes a run's directories (see
/// "What the user's builds cannot touch").
const SH_STOP_RUNNER: &str = r##"# No process of runner may run while root deletes a run's directories, and none survives the
# run: its crontab goes first (it could start new processes), then every process of runner is
# killed, round after round, until none is left; after 30 rounds this fails.
stop_runner() {
  crontab -r -u runner > /dev/null 2>&1 || true
  local round
  for round in $(seq 30); do
    pkill -KILL -u runner > /dev/null 2>&1 || true
    if ! pgrep -u runner > /dev/null 2>&1; then return 0; fi
    sleep 0.5
  done
  echo "error: processes of runner still run: $(pgrep -l -u runner | tr '\n' ' ')"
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
work=@WORK@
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
# Build results are collected and uploaded by the user that made them, so root never follows
# a link the build could have made. A fixed text: $1 is the work directory, $2 the destination.
collect='cd "$1" 2>/dev/null || exit 0
stage=$(mktemp -d) || exit 1
if [ -d target/nextest ]; then
  (cd target && find nextest -type f -name junit.xml -exec cp --parents {} "$stage/" \;)
fi
if [ -d target/criterion ]; then
  (cd target && find criterion -type f -name "*.json" -exec cp --parents {} "$stage/" \;)
fi
aws s3 cp "$stage" "$2" --recursive --no-follow-symlinks --only-show-errors
status=$?
rm -rf "$stage"
exit $status'
@STOP_RUNNER@
code=1
mkdir -p /var/console/active "$out"
touch "/var/console/active/$run" /var/console/last-activity
finish() {
  local status=$?
  echo "$code" > "$out/exit-code"
  "${as_user[@]}" "${build_env[@]}" /opt/cargo/bin/sccache --show-stats > "$out/sccache.txt" 2>&1
  "${as_user[@]}" "${build_env[@]}" bash -c "$collect" collect "$work" "s3://$bucket/results/$run/" \
    || echo "warning: uploading the build results failed"
  # Root's own files only: the log, the status, the cache statistics.
  aws s3 cp "$out" "s3://$bucket/results/$run/" --recursive --no-follow-symlinks --only-show-errors \
    || echo "warning: uploading the results failed"
  cd /
  if stop_runner; then
    rm -rf "$out" "$work"
  else
    echo "warning: $work and $out are left in place"
  fi
  rm -f "/var/console/active/$run"
  touch /var/console/last-activity
  # SSM reboots the instance when a script exits with 194; the true status is in exit-code.
  if [ "$status" -eq 194 ]; then echo "note: exit status 194 is reported to SSM as 1"; exit 1; fi
}
trap finish EXIT
echo "== identity"
"${as_user[@]}" id
echo "== fetch $run"
stop_runner || exit
rm -rf "$work"
aws s3 cp "s3://$bucket/bundles/$run.bundle" "$out/src.bundle" --only-show-errors || exit
git init -q "$work" || exit
git -C "$work" fetch -q "$out/src.bundle" HEAD || exit
git -C "$work" -c advice.detachedHead=false checkout -q --detach FETCH_HEAD || exit
rm -f "$out/src.bundle"
cd "$work" || exit
echo "== commit $(git rev-parse --short HEAD)"
if ! grep -qs junit .config/nextest.toml; then
  mkdir -p .config
  printf '\n[profile.default.junit]\npath = "junit.xml"\n\n[profile.ci.junit]\npath = "junit.xml"\n' \
    >> .config/nextest.toml
fi
if [ "${#as_user[@]}" -gt 0 ]; then chown -R runner:runner "$work" || exit; fi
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
"${as_user[@]}" "${build_env[@]}" timeout -k 60 "$(left)" @PROGRAM@ "${cargo_args[@]}" 2>&1 \
  | tee "$out/cargo.log"
code=${PIPESTATUS[0]}
echo "== @PROGRAM_NAME@ exited with $code after $(( $(date +%s) - started )) s"
exit "$code"
"##;

/// The SYSTEM part of a Windows job: markers, no process of the user left and a clean working
/// directory, the run's two files that SYSTEM reads, the environment of the run, the user's
/// scheduled task (a password task, or on a desktop builder an interactive one; a child process
/// with `--as-system`), the log stream, and the cleanup, which unregisters the task (and so
/// drops a stored password), ends every process of the user, and deletes the run's
/// directories. It calls programs by full path only, gives `console-runner` Modify on this
/// run's two directories only, and reads only `job.log` and `exit-code`, through the handles of
/// [`PS_RUN_FILE`].
const WINDOWS_JOB: &str = r##"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false } catch { }
$system = "$env:SystemRoot\System32"
$env:Path = "$system;$env:SystemRoot;$system\WindowsPowerShell\v1.0"
$powershell = "$system\WindowsPowerShell\v1.0\powershell.exe"
$run = @RUN@
$work = @WORK@
$out = @OUT@
$asSystem = @AS_SYSTEM@
$desktop = @DESKTOP@
$timeoutMinutes = @TIMEOUT_MIN@
$taskScript = 'C:\console\tasks\task.ps1'
$taskName = 'console-run'
$environmentFile = 'C:\console\tasks\environment.json'
$body = @'
@BODY@
'@
@REMOVE_TREE@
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
  # Before SYSTEM touches the run's directories no process of console-runner is left; a
  # desktop builder's user is logged off first, and its fresh session is kept.
  if ($desktop) {
    $fresh = Reset-Desktop
    Stop-Runner $fresh[0] $fresh[1]
  } else {
    Stop-Runner
  }
}
function Write-RunEnvironment {
  # The run's environment, made by SYSTEM: the machine's variables, the system folders, and
  # console-runner's profile from the profile list. Nothing comes from the user's saved
  # variables or its registry, which an earlier run could have changed; the task's script
  # replaces its whole environment with this one.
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
New-Item -ItemType Directory -Force -Path 'C:\console\active', 'C:\console\tasks' | Out-Null
New-Item -ItemType File -Force -Path "C:\console\active\$run" | Out-Null
[System.IO.File]::WriteAllText('C:\console\last-activity', $run)
$code = 1
$process = $null
$logFile = $null
$exitFile = $null
try {
  Clear-Runner
  Remove-Tree $work
  Remove-Tree $out
  if (Test-Path -LiteralPath $work) { throw "the working directory $work could not be cleaned" }
  New-Item -ItemType Directory -Path $work, $out | Out-Null
  # Made and opened before the runner has any access to the output directory.
  $logFile = Open-RunFile (Join-Path $out 'job.log')
  $exitFile = Open-RunFile (Join-Path $out 'exit-code')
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
    # console-runner may change what is in the run's two directories, nothing else. It owns
    # the working directory (git refuses a repository the user does not own), not the output
    # directory, which holds the two files SYSTEM reads.
    foreach ($dir in @($work, $out)) {
      & "$system\icacls.exe" $dir /grant 'console-runner:(OI)(CI)M' | Out-Null
      if ($LASTEXITCODE -ne 0) { throw "icacls /grant $dir exited with $LASTEXITCODE" }
    }
    & "$system\icacls.exe" $work /setowner 'console-runner' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls /setowner $work exited with $LASTEXITCODE" }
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
        break
      }
    }
    Start-Sleep -Seconds 2
  }
  Show-Log $true
  $text = [System.Text.Encoding]::ASCII.GetString((Read-RunFile $exitFile 0)).Trim()
  if ($text -match '^-?\d{1,10}$') { $code = [int]$text } elseif ($text) { Write-Output 'error: exit-code does not hold a number' }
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
  $cleared = $true
  try { Clear-Runner } catch { $cleared = $false; Write-Output "error: $_; the run's directories are left for the next run" }
  if ($cleared) {
    Remove-Tree $out
    Remove-Tree $work
  }
  Remove-Item -Force -Path $taskScript, $environmentFile, "C:\console\active\$run" -ErrorAction SilentlyContinue
  [System.IO.File]::WriteAllText('C:\console\last-activity', $run)
}
# SSM restarts the instance when a script exits with 3010; the true status is in exit-code.
if ($code -eq 3010) { Write-Output 'note: exit status 3010 is reported to SSM as 1'; exit 1 }
exit $code
"##;

/// The part of a Windows job that runs as `console-runner` (or as SYSTEM with `--as-system`):
/// the run's environment, identity, fetch, clone, cargo, and collecting and uploading the
/// results. It writes everything to `job.log`; its status goes to `exit-code`, which together
/// with the task's end tells the SYSTEM part that it is done.
const WINDOWS_JOB_BODY: &str = r##"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
if (@EXPLICIT_ENV@) {
  # The environment SYSTEM made for this run (see the job): every inherited variable is
  # replaced, so nothing of console-runner's saved or volatile variables reaches the build.
  $fixed = Get-Content -LiteralPath 'C:\console\tasks\environment.json' -Raw -Encoding UTF8 | ConvertFrom-Json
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
$run = @RUN@
$bucket = @BUCKET@
$work = @WORK@
$out = @OUT@
$desktop = @DESKTOP@
$log = New-Object System.IO.StreamWriter("$out\job.log", $true, (New-Object System.Text.UTF8Encoding $false))
$log.AutoFlush = $true
# A desktop job's screenshots: the whole desktop every few seconds, kept when it changed, in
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
}
$screens = $null
if ($desktop) {
  $screens = [PowerShell]::Create()
  $null = $screens.AddScript($screenLoop).AddArgument("$out\screenshots").AddArgument(@SHOT_EVERY@).AddArgument(@SHOT_MAX@)
  $null = $screens.BeginInvoke()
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
    $dest = Join-Path $out $_.FullName.Substring($target.Length + 1)
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dest) | Out-Null
    Copy-Item -Path $_.FullName -Destination $dest
  }
}
$code = 1
try {
  $log.WriteLine('== identity')
  Invoke-Step "$env:SystemRoot\System32\whoami.exe" @('/user', '/groups')
  $log.WriteLine("profile: $env:USERPROFILE")
  $log.WriteLine("== fetch $run")
  Invoke-Step $aws @('s3', 'cp', "s3://$bucket/bundles/$run.bundle", "$out\src.bundle", '--only-show-errors')
  Invoke-Step $git @('init', '-q', $work)
  Invoke-Step $git @('-C', $work, '-c', 'core.autocrlf=false', 'fetch', '-q', "$out\src.bundle", 'HEAD')
  Invoke-Step $git @('-C', $work, '-c', 'core.autocrlf=false', '-c', 'advice.detachedHead=false', 'checkout', '-q', '--detach', 'FETCH_HEAD')
  Remove-Item -Force -Path "$out\src.bundle"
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
    $shots = @(Get-ChildItem -Path "$out\screenshots" -Filter '*.png' -ErrorAction SilentlyContinue).Count
    $log.WriteLine("== screenshots of the desktop: $shots")
  }
  Set-Location -Path 'C:\'
  Copy-Results 'nextest' 'junit.xml'
  Copy-Results 'criterion' '*.json'
  & $sccache --show-stats 2>&1 | ForEach-Object { if ($_ -is [System.Management.Automation.ErrorRecord]) { $_.Exception.Message } else { "$_" } } | Set-Content -Path "$out\sccache.txt" -Encoding ASCII
  # exit-code is a run file: SYSTEM made it and keeps it open for reading, so it is opened as
  # it is (no re-creation) and shared for reading and writing.
  try {
    $exitStream = New-Object System.IO.FileStream("$out\exit-code", 'Open', 'Write', 'ReadWrite')
    $exitBytes = [System.Text.Encoding]::ASCII.GetBytes("$code")
    $exitStream.SetLength(0)
    $exitStream.Write($exitBytes, 0, $exitBytes.Length)
    $exitStream.Dispose()
  } catch {
    $log.WriteLine("error: writing exit-code: $_")
  }
  $log.WriteLine('== uploading the results')
  # The log is closed first: the CLI cannot read a file that is still open for writing.
  $log.Close()
  $global:LASTEXITCODE = 1
  $uploadOutput = & $aws s3 cp $out "s3://$bucket/results/$run/" --recursive --no-follow-symlinks --only-show-errors 2>&1 | ForEach-Object { if ($_ -is [System.Management.Automation.ErrorRecord]) { $_.Exception.Message } else { "$_" } }
  $uploaded = $LASTEXITCODE
  if ($uploaded -ne 0) {
    $log = New-Object System.IO.StreamWriter("$out\job.log", $true, (New-Object System.Text.UTF8Encoding $false))
    $uploadOutput | ForEach-Object { $log.WriteLine($_) }
    $log.WriteLine("warning: uploading the results failed ($uploaded)")
    $log.Close()
  }
}
exit $code
"##;

const LINUX_BAKE: &str = r##"set -euo pipefail
# One output stream: SSM logs stdout and stderr separately, which would reorder lines.
exec 2>&1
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
bake=/var/console/bake
rm -rf "$bake"
install -d -o runner -g runner -m 0700 "$bake"
aws s3 cp @BUNDLE_URL@ "$bake/src.bundle" --region @REGION@ --only-show-errors
chown runner:runner "$bake/src.bundle"
# The code of the repository (xtask, the dependencies' build scripts, Zig) runs as runner only.
sudo -u runner -H env RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:@ROOT_PATH@ \
  CARGO_TERM_COLOR=never CONSOLE_DEV_CACHE="$bake/stage" bash -euo pipefail -c '
cd "$1"
git init -q src
git -C src fetch -q "$1/src.bundle" HEAD
git -C src -c advice.detachedHead=false checkout -q --detach FETCH_HEAD
cd src
shift
/opt/cargo/bin/cargo fetch --locked
/opt/cargo/bin/cargo "$@"' build "$bake" @VT_ARGS@
stop_runner
# The developer cache: root's, read-only for runner. Only plain files and directories are taken,
# and only what a build uses: the static library (`lib/` also holds the shared library and its
# version links, which nothing here uses), its headers, its stamp.
install -d -m 0755 -o root -g root @DEV_CACHE@ @DEV_CACHE@/vt
install_vt() {
  local name=$1 stamp=$2 lib=$3
  local from="$bake/stage/vt/$name" to="@DEV_CACHE@/vt/$name" odd
  odd=$(find "$from/lib/$lib" "$from/include" "$from/console-vt.stamp" ! -type f ! -type d -print -quit)
  if [ -n "$odd" ]; then echo "unsafe: $odd is not a plain file or directory"; exit 1; fi
  rm -rf "$to"
  install -d -m 0755 "$to" "$to/lib"
  cp --no-preserve=all "$from/lib/$lib" "$to/lib/"
  cp -R --no-preserve=all "$from/include" "$from/console-vt.stamp" "$to/"
  echo "$stamp  $to/console-vt.stamp" | sha256sum --check --strict --quiet - \
    || { echo "vt: the stamp of $name is not the stamp of the pinned inputs"; exit 1; }
  [ -f "$to/lib/$lib" ] || { echo "vt: $to/lib/$lib is missing"; exit 1; }
  echo "vt: $to, $lib sha256 $(sha256sum "$to/lib/$lib" | cut -d' ' -f1)"
}
@VT_INSTALLS@
rm -rf "$bake"
chown -R -h root:root @DEV_CACHE@
chmod -R go-w @DEV_CACHE@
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
bad=$(find @DEV_CACHE@ /opt/rustup /opt/cargo/bin /opt/cargo/config /opt/cargo/config.toml \( ! -user root -o ! -group root -o \( ! -type l -perm /022 \) \) -print -quit)
if [ -n "$bad" ]; then
  echo "unsafe: $bad is not root's or is writable by its group or others"
  exit 1
fi
echo "ok: everything in @DEV_CACHE@, /opt/rustup, /opt/cargo/bin, and the cargo configuration is root's and not writable by others"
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
stop_runner
apt-get clean
rm -rf /var/lib/apt/lists/* "$dl"
rm -f /var/console/active/bake
touch /var/console/last-activity
sync
echo "== image ready"
"##;

const WINDOWS_BAKE: &str = r##"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
# Every program is called by its full path; the machine Path is not changed.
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
@REMOVE_TREE@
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
New-Item -ItemType Directory -Force -Path 'C:\r' | Out-Null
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
$bake = 'C:\r\bake'
Stop-Runner
Remove-Tree $bake
New-Item -ItemType Directory -Path $bake | Out-Null
Invoke-Native 'C:\Program Files\Amazon\AWSCLIV2\aws.exe' @('s3', 'cp', @BUNDLE_URL@, "$bake\src.bundle", '--region', @REGION@, '--only-show-errors')
# The build's log and status are run files: SYSTEM made them and reads them through its handles.
$buildLog = Open-RunFile "$bake\build.log"
$buildExit = Open-RunFile "$bake\exit-code"
Invoke-Native "$system\icacls.exe" @($bake, '/grant', 'console-runner:(OI)(CI)M') | Out-Null
# The code of the repository (xtask, the dependencies' build scripts, Zig) runs as console-runner
# only.
$buildScript = @'
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$bake = 'C:\r\bake'
$env:RUSTUP_HOME = 'C:\rust\rustup'
$env:CARGO_HOME = 'C:\rust\cargo'
$env:CARGO_TERM_COLOR = 'never'
$env:CONSOLE_DEV_CACHE = "$bake\stage"
$env:Path = 'C:\rust\cargo\bin;C:\Program Files\Git\cmd;' + $env:Path
$log = New-Object System.IO.StreamWriter("$bake\build.log", $true, (New-Object System.Text.UTF8Encoding $false))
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
  Invoke-Step $git @('-C', "$bake\src", '-c', 'core.autocrlf=false', 'fetch', '-q', "$bake\src.bundle", 'HEAD')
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
    $stream = New-Object System.IO.FileStream("$bake\exit-code", 'Open', 'Write', 'ReadWrite')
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
Stop-Runner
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
function Get-Sha256([string]$File) { (Get-FileHash -Algorithm SHA256 -LiteralPath $File).Hash.ToLowerInvariant() }
# The ConPTY pair is checked against its pins (console_pty::pin) where SYSTEM keeps it.
foreach ($pinned in @CONPTY_FILES@) {
  $to = Join-Path $devCache $pinned[0]
  Copy-Checked (Join-Path $stage $pinned[0]) $to
  $hash = Get-Sha256 $to
  if ($hash -ne $pinned[1]) { throw "conpty: $to has sha256 $hash, not the pinned $($pinned[1])" }
  Write-Output "conpty: $to sha256 $hash (pinned)"
}
# Each library: what a build uses (the library, its headers, its stamp), with the stamp of the
# pinned inputs.
foreach ($library in @VT_LIBRARIES@) {
  $to = Join-Path $devCache $library[0]
  Remove-Tree $to
  foreach ($part in 'lib', 'include', 'console-vt.stamp') { Copy-Checked (Join-Path (Join-Path $stage $library[0]) $part) (Join-Path $to $part) }
  if ((Get-Sha256 "$to\console-vt.stamp") -ne $library[1]) { throw "vt: the stamp of $to is not the stamp of the pinned inputs" }
  $lib = Join-Path $to "lib\$($library[2])"
  if (-not (Test-Path -LiteralPath $lib -PathType Leaf)) { throw "vt: $lib is missing" }
  Write-Output "vt: $to, $($library[2]) sha256 $(Get-Sha256 $lib)"
}
Remove-Tree $bake
if (Test-Entry $bake) { throw "$bake could not be deleted" }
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
Write-Output '== console-runner check (password task, run level Limited, like every run): identity, the user settings of the image, and what a run may not do'
$checkDir = 'C:\r\check'
$canary = 'C:\console\canary'
Remove-Tree $checkDir
Remove-Tree $canary
New-Item -ItemType Directory -Force -Path $checkDir, $canary | Out-Null
# A run's output directory: owned by SYSTEM, console-runner may change what is in it, and
# job.log is a run file SYSTEM made and reads through its own handle.
$runFile = Open-RunFile "$checkDir\job.log"
Invoke-Native "$system\icacls.exe" @($checkDir, '/grant', 'console-runner:(OI)(CI)M') | Out-Null
# A directory of SYSTEM's that a run points junctions at; deleting the run's trees must not
# touch it.
Set-Content -Path "$canary\keep.txt" -Value 'canary'
# Owned by SYSTEM, not Administrators: a cleanup that followed a junction and took ownership
# would show in the owner.
foreach ($item in $canary, "$canary\keep.txt") { Invoke-Native "$system\icacls.exe" @($item, '/setowner', '*S-1-5-18') | Out-Null }
$canaryBefore = (Get-Acl -LiteralPath $canary).Sddl + ' | ' + (Get-Acl -LiteralPath "$canary\keep.txt").Sddl
$checkScript = @'
$ErrorActionPreference = 'Continue'
$system = "$env:SystemRoot\System32"
$dir = 'C:\r\check'
$report = "$dir\check.txt"
function Note([string]$Text) { Add-Content -LiteralPath $report -Value $Text -Encoding UTF8 }
& "$system\whoami.exe" /user /groups | Out-File -LiteralPath $report -Encoding utf8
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
# What a run may do to a file SYSTEM reads: write to it, nothing else.
$runFile = "$dir\job.log"
try { [System.IO.File]::AppendAllText($runFile, "appended by console-runner`n"); Note 'run file: append allowed' } catch { Note "run file: append refused: $_" }
try { Remove-Item -LiteralPath $runFile -Force -ErrorAction Stop; Note 'run file: delete ALLOWED' } catch { Note 'run file: delete refused' }
try { Rename-Item -LiteralPath $runFile -NewName 'moved.log' -ErrorAction Stop; Note 'run file: rename ALLOWED' } catch { Note 'run file: rename refused' }
& "$system\icacls.exe" $runFile /grant 'console-runner:(F)' 2>&1 | Out-Null
if ($LASTEXITCODE -eq 0) { Note 'run file: permission change ALLOWED' } else { Note 'run file: permission change refused' }
& "$system\icacls.exe" $dir /grant 'console-runner:(OI)(CI)(F)' 2>&1 | Out-Null
if ($LASTEXITCODE -eq 0) { Note 'run directory: permission change ALLOWED' } else { Note 'run directory: permission change refused' }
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
# A tree that locks SYSTEM out, with a junction to a directory of SYSTEM's.
$tree = "$dir\locked"
New-Item -ItemType Directory -Force -Path "$tree\sub" | Out-Null
Set-Content -LiteralPath "$tree\sub\locked.txt" -Value 'locked'
& "$system\cmd.exe" /d /c mklink /j "$tree\sub\link" 'C:\console\canary' 2>&1 | Out-Null
& "$system\icacls.exe" "$tree\sub\locked.txt" /inheritance:r /grant:r 'console-runner:(F)' 2>&1 | Out-Null
& "$system\icacls.exe" "$tree\sub" /inheritance:r /grant:r 'console-runner:(OI)(CI)(F)' 2>&1 | Out-Null
& "$system\icacls.exe" $tree /inheritance:r /grant:r 'console-runner:(OI)(CI)(F)' 2>&1 | Out-Null
Note ('locked tree: junction {0}' -f (Test-Path -LiteralPath "$tree\sub\link\keep.txt"))
# The root of a run's tree turned into a junction to a directory of SYSTEM's.
& "$system\cmd.exe" /d /c mklink /j "$dir\root-link" 'C:\console\canary' 2>&1 | Out-Null
Note ('root link: junction {0}' -f (Test-Path -LiteralPath "$dir\root-link\keep.txt"))
# A process that outlives this task and holds a file in a tree open (no sharing), so that the
# tree cannot be deleted while it runs; and a scheduled task of the user's own, if Windows lets
# it register one.
New-Item -ItemType Directory -Force -Path "$dir\held" | Out-Null
$holder = Start-Process -FilePath "$system\WindowsPowerShell\v1.0\powershell.exe" -ArgumentList @('-NoProfile', '-NonInteractive', '-Command', "`$held = [System.IO.File]::Open('$dir\held\open.txt', 'OpenOrCreate', 'ReadWrite', 'None'); Start-Sleep -Seconds 900") -WindowStyle Hidden -PassThru
$deadline = (Get-Date).AddSeconds(30)
while (-not (Test-Path -LiteralPath "$dir\held\open.txt") -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 200 }
Note ('leftover process: {0}, holds a file {1}' -f $holder.Id, (Test-Path -LiteralPath "$dir\held\open.txt"))
try {
  Register-ScheduledTask -TaskName 'console-runner-own' -Action (New-ScheduledTaskAction -Execute "$system\cmd.exe" -Argument '/d /c exit 0') -Trigger (New-ScheduledTaskTrigger -Once -At (Get-Date).AddHours(1)) -ErrorAction Stop | Out-Null
  Note 'own task: registered'
} catch {
  Note "own task: refused ($($_.Exception.Message))"
}
Note 'check: done'
'@
Set-Content -Path 'C:\console\tasks\check.ps1' -Value $checkScript -Encoding UTF8
Start-RunnerTask 'console-run-check' 'C:\console\tasks\check.ps1' 10
$deadline = (Get-Date).AddMinutes(5)
while (-not ((Test-Path -LiteralPath "$checkDir\check.txt") -and (Select-String -LiteralPath "$checkDir\check.txt" -Pattern 'check: done' -SimpleMatch -Quiet))) {
  if ((Get-Date) -gt $deadline) {
    throw ('the console-runner check did not finish; task result 0x{0:X8}' -f (Get-ScheduledTaskInfo -TaskName 'console-run-check').LastTaskResult)
  }
  Start-Sleep -Seconds 2
}
# The task's script is done; the process it left running may keep the task listed as running.
# Stop-Runner removes the task below, after the control that the process outlived it.
$deadline = (Get-Date).AddSeconds(30)
while ((Get-ScheduledTask -TaskName 'console-run-check').State -eq 'Running' -and (Get-Date) -lt $deadline) { Start-Sleep -Seconds 2 }
Write-Output ('check task: {0}' -f (Get-ScheduledTask -TaskName 'console-run-check').State)
$report = @(Get-Content -Path "$checkDir\check.txt")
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
Test-Report 'run file: append allowed' 'console-runner cannot write a run file'
Test-Report 'run file: delete refused' 'console-runner can delete a run file'
Test-Report 'run file: rename refused' 'console-runner can rename a run file'
Test-Report 'run file: permission change refused' 'console-runner can change the permissions of a run file'
Test-Report 'run directory: permission change refused' 'console-runner can change the permissions of the output directory'
Test-Report 'toolchain: cargo cache writable' 'console-runner cannot write the cargo cache'
if ($report -match '^toolchain: .* ALLOWED$') { throw ('console-runner can change the toolchain: ' + (@($report -match '^toolchain: .* ALLOWED$') -join '; ')) }
Write-Output ('ok: console-runner can neither rename, write, nor add to what runs execute and read ({0} attempts refused)' -f @($report -match '^toolchain: .* refused$').Count)
$text = [System.Text.Encoding]::UTF8.GetString((Read-RunFile $runFile 0))
$runFile.Dispose()
if (-not $text.Contains('appended by console-runner')) { throw 'SYSTEM does not read what console-runner wrote to its run file' }
Write-Output 'ok: SYSTEM reads the run file through its handle'
Test-Report 'locked tree: junction True' 'the locked tree with its junction was not made'
Test-Report 'root link: junction True' 'the junction at the root of a tree was not made'
# Controls: the run did lock SYSTEM out of its tree (SYSTEM cannot list it), and a process of
# console-runner outlived its task, holding a file of a tree open.
$listed = $true
try { $null = Get-ChildItem -LiteralPath "$checkDir\locked" -Force -ErrorAction Stop } catch { $listed = $false }
if ($listed) { throw 'the locked tree did not lock SYSTEM out; the cleanup check proves nothing' }
Write-Output 'control: SYSTEM cannot list the locked tree'
$leftover = @(Get-Process -IncludeUserName -ErrorAction SilentlyContinue | Where-Object { $_.UserName -like '*\console-runner' })
if ($leftover.Count -eq 0 -or -not ($report -match '^leftover process: \d+, holds a file True$')) { throw 'no process of console-runner outlived the check task; the kill check proves nothing' }
Write-Output "control: $($leftover.Count) process(es) of console-runner outlived the check task, one holding a file"
Stop-Runner
if (@(Get-Process -IncludeUserName -ErrorAction SilentlyContinue | Where-Object { $_.UserName -like '*\console-runner' }).Count -gt 0) { throw 'processes of console-runner survived Stop-Runner' }
if (Get-ScheduledTask -TaskName 'console-run-check' -ErrorAction SilentlyContinue) { throw 'the check task of console-runner survived Stop-Runner' }
Write-Output 'ok: no process and no scheduled task of console-runner is left'
if ($report -contains 'own task: registered') {
  if (Get-ScheduledTask -TaskName 'console-runner-own' -ErrorAction SilentlyContinue) { throw 'the scheduled task console-runner made survived Stop-Runner' }
  Write-Output 'ok: the scheduled task console-runner made is gone'
} else {
  Write-Output (@($report -match '^own task: ') -join '')
}
Remove-Tree "$checkDir\held"
if (Test-Entry "$checkDir\held") { throw 'SYSTEM could not delete the tree the leftover process held' }
Write-Output 'ok: SYSTEM deleted the tree the leftover process held'
Remove-Tree "$checkDir\locked"
if (Test-Entry "$checkDir\locked") { throw 'SYSTEM could not delete a tree that locks it out' }
Remove-Tree "$checkDir\root-link"
if (Test-Entry "$checkDir\root-link") { throw 'SYSTEM could not delete a junction at the root of a tree' }
$canaryAfter = (Get-Acl -LiteralPath $canary).Sddl + ' | ' + (Get-Acl -LiteralPath "$canary\keep.txt").Sddl
if (-not (Test-Path -LiteralPath "$canary\keep.txt") -or $canaryAfter -ne $canaryBefore) { throw "a cleanup followed a junction: $canaryBefore became $canaryAfter" }
Write-Output 'ok: SYSTEM deleted the locked tree and a junction at the root of a tree, and followed neither junction'
Remove-Tree $checkDir
Remove-Tree $canary
Remove-Item -Force -Path 'C:\console\tasks\check.ps1'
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
# it owns (with no more than read access) is unsafe too; the checks must say so for both.
$cargoCache = 'C:\rust\cargo\registry'
if (-not (Test-Writable $cargoCache)) { throw "the writability check does not detect console-runner's access to $cargoCache" }
if (@(Find-Writable $cargoCache).Count -eq 0) { throw "the recursive check does not detect console-runner's access to $cargoCache" }
Write-Output "control: $cargoCache (console-runner's cargo cache, as intended) is detected"
$owned = 'C:\r\owned'
New-Item -ItemType Directory -Force -Path $owned | Out-Null
Invoke-Native "$system\icacls.exe" @($owned, '/setowner', 'console-runner') | Out-Null
$detected = Test-Writable $owned
Remove-Tree $owned
if (-not $detected) { throw "the writability check does not detect a directory owned by console-runner" }
Write-Output 'control: a directory owned by console-runner (read access only) is detected'
$unsafe = @()
$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine') -split ';' | Where-Object { $_.Trim() }
foreach ($entry in @($machinePath) + @('C:\console', 'C:\console\tasks', 'C:\console\active', 'C:\r', 'C:\rust')) {
  $dir = [Environment]::ExpandEnvironmentVariables($entry.Trim()).TrimEnd('\')
  if (Test-Writable $dir) { $unsafe += $dir; Write-Output "unsafe: $dir" } else { Write-Output "ok: $dir" }
}
foreach ($root in @($devCache, 'C:\rust\rustup', $cargoBin, 'C:\rust\cargo\config', 'C:\rust\cargo\config.toml', 'C:\.cargo')) {
  $found = @(Find-Writable $root)
  if ($found.Count -gt 0) { $unsafe += $found; $found | ForEach-Object { Write-Output "unsafe: $_" } } else { Write-Output "ok: everything in $root" }
}
if (($machinePath | ForEach-Object { $_.Trim().TrimEnd('\') }) -contains $cargoBin) { $unsafe += "$cargoBin on the machine Path" }
if ($unsafe.Count -gt 0) { throw ('owned or writable by console-runner or its groups: ' + ($unsafe -join ', ')) }
Write-Output '== EC2Launch reset (user data runs again on instances launched from the image)'
Invoke-Native "$env:ProgramFiles\Amazon\EC2Launch\EC2Launch.exe" @('reset', '-c')
Remove-Tree $dl
Remove-Item -Force -Path 'C:\console\active\bake'
Set-Content -Path 'C:\console\last-activity' -Value 'bake'
Write-VolumeCache -DriveLetter C
Write-Output '== image ready'
"##;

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
            desktop: true,
            timeout_minutes: 60,
        })
    }

    #[test]
    fn a_desktop_builder_logs_its_user_on_with_a_password_only_lsa_holds() {
        let plain = user_data(Os::Windows, false);
        let desktop = user_data(Os::Windows, true);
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
        assert_eq!(user_data(Os::LinuxArm64, true), user_data(Os::LinuxArm64, false));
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
        assert!(
            script.contains("    $fresh = Reset-Desktop\n    Stop-Runner $fresh[0] $fresh[1]\n")
        );
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(body.contains("$desktop = $true\n"));
        assert!(body.contains(&format!(
            ".AddArgument(\"$out\\screenshots\").AddArgument({SCREENSHOT_EVERY_SECS}).AddArgument({SCREENSHOT_MAX})"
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
            ["aarch64-pc-windows-msvc", "x86_64-unknown-linux-gnu", "aarch64-apple-darwin"]
        );
        assert!(Toolchain::parse("[toolchain]\nchannel = \"1.97; rm -rf /\"").is_err());
        assert!(Toolchain::parse("[other]").is_err());
    }

    #[test]
    fn user_data_installs_a_guard_that_survives_reboots_and_holds_no_instance_value() {
        let linux = user_data(Os::LinuxArm64, false);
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

        let windows = user_data(Os::Windows, false);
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
        assert_eq!(user_data(Os::LinuxArm64, false), linux);
        assert!(!linux.contains("2026") && !windows.contains("2026"));
    }

    #[test]
    fn the_guard_deadline_is_the_earlier_of_the_tag_and_boot_plus_the_maximum_lifetime() {
        let linux = user_data(Os::LinuxArm64, false);
        assert!(linux.contains("deadline=$(( boot + 180 * 60 ))"));
        assert!(linux.contains("if [ \"$tagged\" -lt \"$deadline\" ]; then deadline=$tagged; fi"));
        let windows = user_data(Os::Windows, false);
        assert!(windows.contains("$deadline = $boot.AddMinutes(180)"));
        assert!(windows.contains("if ($tagged -lt $deadline) { $deadline = $tagged }"));
    }

    #[test]
    fn the_guard_uses_system_programs_by_full_path_or_a_fixed_path() {
        let linux = user_data(Os::LinuxArm64, false);
        assert_eq!(linux.matches(&format!("export PATH={LINUX_ROOT_PATH}\n")).count(), 2);
        assert!(!linux.contains("/opt/cargo"));
        let windows = user_data(Os::Windows, false);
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
            desktop: false,
            timeout_minutes: 60,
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
            desktop: false,
            timeout_minutes: 45,
        })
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
            let linux_bake = bake(Os::LinuxArm64, &toolchain(), &source());
            let plain_job = linux_job(false);
            let scripts = [
                ("user-data.sh", user_data(Os::LinuxArm64, false)),
                ("job.sh", unwrapped(&plain_job).to_string()),
                (
                    "direct-job.sh",
                    unwrapped(&direct_job(Os::LinuxArm64, &["nextest"], &["x"])).to_string(),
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
        let windows_bake = bake(Os::Windows, &toolchain(), &source());
        let windows_data = user_data(Os::Windows, true);
        let data = windows_data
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
        assert!(script.contains("chown -R runner:runner \"$work\""));
        assert!(script.contains("work='/var/console/work'"));
        assert!(script.contains("SCCACHE_S3_KEY_PREFIX='cache/linux-arm64/'"));
        assert!(script.contains("SCCACHE_SERVER_PORT=4226"));
        assert!(script.contains("--recursive --no-follow-symlinks"));
        assert!(script.contains("if [ \"$status\" -eq 194 ]; then"));
        assert!(script.contains("trap finish EXIT"));
        // The command timeout (60 minutes here) bounds both commands; SSM's own limit is longer.
        assert!(script.contains("\ndeadline=$(( $(date +%s) + 3600 ))\n"));
        assert!(
            script.contains(" timeout -k 60 \"$(left)\" /opt/cargo/bin/cargo \"${cargo_args[@]}\"")
        );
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
        assert!(script.contains("$work = 'C:\\r\\work'"));
        assert!(script.contains("$out = 'C:\\r\\out-r1'"));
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
    fn the_windows_job_unregisters_its_task_and_never_follows_links() {
        let script = windows_job(false, &["check"]);
        // The wrapper's finally block is the last one in the script.
        let cleanup = script.rsplit("} finally {\n  $ErrorActionPreference = 'Continue'").next();
        let cleanup = cleanup.expect("the outer finally block");
        assert!(cleanup.contains("Stop-ScheduledTask -TaskName $taskName"));
        assert!(cleanup.contains("Unregister-ScheduledTask -TaskName $taskName -Confirm:$false"));
        assert!(cleanup.contains("Write-Output \"== task $taskName unregistered\""));
        assert!(script.contains("& \"$system\\cmd.exe\" /d /c rmdir /s /q $Path"));
        assert!(!script.contains("Remove-Item -Recurse"), "Remove-Item can follow junctions");
        assert!(script.contains("if ($code -eq 3010) {"));
        // A merged stderr line is printed as its text, never as a raw error record (an empty one
        // would print as "System.Management.Automation.RemoteException").
        let bake = bake(Os::Windows, &toolchain(), &source());
        for text in [&script, &bake] {
            assert!(!text.contains("ForEach-Object { \"$_\" }"));
            assert!(!text.contains("ForEach-Object { $log.WriteLine(\"$_\") }"));
        }
        // Results are collected and uploaded by the user's own task, not by SYSTEM.
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(body.contains("Copy-Results 'nextest' 'junit.xml'"));
        assert!(body.contains("--recursive --no-follow-symlinks"));
        // The log is closed before the upload reads it (the CLI cannot read an open file).
        let close = body.find(
            "  $log.Close()\n  $global:LASTEXITCODE = 1\n  $uploadOutput = & $aws s3 cp $out",
        );
        assert!(close.is_some(), "the log must be closed right before the upload");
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
        // console-runner may modify this run's two directories, and nothing else; it owns the
        // working directory only, never the output directory with the files SYSTEM reads.
        assert!(
            wrapper.contains("& \"$system\\icacls.exe\" $dir /grant 'console-runner:(OI)(CI)M'")
        );
        assert!(wrapper.contains("foreach ($dir in @($work, $out)) {"));
        assert!(wrapper.contains("& \"$system\\icacls.exe\" $work /setowner 'console-runner'"));
        assert_eq!(wrapper.matches("/setowner").count(), 2, "one call and its error message");
        assert!(!wrapper.contains("$out /setowner") && !wrapper.contains("$dir /setowner"));
    }

    #[test]
    fn system_reads_only_its_own_run_files_through_handles_it_opened_first() {
        let script = windows_job(false, &["check"]);
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        let wrapper = script.replace(body, "");
        // Made by SYSTEM, opened, and only then is the runner given access to the directory.
        let log = wrapper.find("$logFile = Open-RunFile (Join-Path $out 'job.log')").unwrap();
        let exit = wrapper.find("$exitFile = Open-RunFile (Join-Path $out 'exit-code')").unwrap();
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
        for by_name in [
            "Get-Content -LiteralPath $exitFile",
            "Get-Content -LiteralPath $log",
            "Test-Path $exitFile",
        ] {
            assert!(!wrapper.contains(by_name), "{by_name}");
        }
        // The user's part writes the exit code into the file as it is, sharing it with SYSTEM's
        // handle (re-creating it, as Set-Content does, fails while SYSTEM holds it).
        assert!(body.contains(
            "New-Object System.IO.FileStream(\"$out\\exit-code\", 'Open', 'Write', 'ReadWrite')"
        ));
        assert!(!body.contains("Set-Content -Path \"$out\\exit-code\""));
        assert!(body.contains("$log.WriteLine(\"error: writing exit-code: $_\")"));
        // The handles are closed before the tree is deleted.
        let cleanup = wrapper.rsplit("} finally {\n  $ErrorActionPreference = 'Continue'").next();
        let cleanup = cleanup.unwrap();
        assert!(
            cleanup.find("$logFile.Dispose()").unwrap() < cleanup.find("Remove-Tree $out").unwrap()
        );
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
    fn system_takes_a_locked_tree_back_without_following_links() {
        let tree = PS_REMOVE_TREE;
        let code: Vec<&str> =
            tree.lines().filter(|line| !line.trim_start().starts_with('#')).collect();
        // A link at the root is deleted as a link (rmdir without /s), never walked.
        let root = tree.find("  if ($attributes -band $isLink) {\n").unwrap();
        let unlink = tree.find("& \"$system\\cmd.exe\" /d /c rmdir /q $Path 2>&1").unwrap();
        let walk = tree.find("& \"$system\\cmd.exe\" /d /c rmdir /s /q $Path 2>&1").unwrap();
        assert!(root < unlink && unlink < walk);
        assert!(
            tree.contains("try { return [IO.File]::GetAttributes($Entry) } catch { return $null }")
        );
        // Never the recursive modes of takeown and icacls (they follow junctions), and every
        // icacls call acts on a link itself (/l).
        for recursive in [" /r", " /t", "/skipsl"] {
            assert!(!code.iter().any(|line| line.contains(recursive)), "{recursive}");
        }
        let icacls: Vec<&&str> = code.iter().filter(|l| l.contains("icacls.exe")).collect();
        assert!(!icacls.is_empty() && icacls.iter().all(|l| l.contains(" /l ")), "{icacls:?}");
        assert!(tree.contains("& \"$system\\takeown.exe\" /f $Entry /a 2>&1 | Out-Null"));
        // A directory is taken back first, then checked: entered only if it is a real directory
        // then; links in it are taken back as links and never queued; the walk is bounded.
        let take = tree.find("        Grant-Entry $dir\n").unwrap();
        let check = tree
            .find(
                "        if (($null -eq $attributes) -or ($attributes -band $isLink)) { continue }",
            )
            .unwrap();
        let list = tree.find("Get-ChildItem -LiteralPath $dir -Force -Directory").unwrap();
        assert!(take < check && check < list);
        assert!(tree.contains("          if ($entry.Attributes -band $isLink) {\n            Grant-Entry $entry.FullName\n          } else {\n            $queue.Enqueue($entry.FullName)\n"));
        assert_eq!(tree.matches("$queue.Enqueue(").count(), 2, "the top and real directories");
        assert!(tree.contains("while ($queue.Count -gt 0 -and $taken -lt 1000) {"));
        assert!(tree.contains("Write-Output \"warning: $Path could not be deleted\""));
        // The programs' standard error never ends the caller, which runs under 'Stop'.
        let local = tree.find("  $ErrorActionPreference = 'Continue'\n").unwrap();
        assert!(local < root);
        // A run never starts on what an earlier run left.
        let job = windows_job(false, &["check"]);
        assert!(job.contains(
            "if (Test-Path -LiteralPath $work) { throw \"the working directory $work could not be cleaned\" }"
        ));
        // The job and the bake use this one function.
        assert!(job.contains(tree));
        assert!(bake(Os::Windows, &toolchain(), &source()).contains(tree));
    }

    #[test]
    fn no_process_of_the_user_runs_while_system_or_root_cleans_up() {
        // Windows: the user's own scheduled tasks, then its processes, round after round; a
        // failure is loud.
        let stop = PS_STOP_RUNNER;
        let tasks = stop.find("Unregister-ScheduledTask -TaskName $task.TaskName").unwrap();
        let kill =
            stop.find("foreach ($process in $left) { try { $process.Kill() } catch { } }").unwrap();
        assert!(tasks < kill);
        assert!(stop.contains("($_.Principal.UserId -match '(^|\\\\)console-runner$') -or ($_.Principal.UserId -eq $sid)"));
        assert!(stop.contains("for ($round = 0; $round -lt 30; $round++) {"));
        assert!(stop.contains("    if ($left.Count -eq 0) { return }\n"));
        assert!(stop.contains("throw ('processes of console-runner still run: '"));
        for script in [windows_job(false, &["check"]), desktop_job(), windows_job(true, &["x"])] {
            assert!(script.contains(stop));
            // At the start, before the first Remove-Tree; at the end, before the cleanup, which
            // is skipped (and reported) when processes are left.
            let start =
                script.find("try {\n  Clear-Runner\n  Remove-Tree $work\n  Remove-Tree $out\n");
            assert!(start.is_some());
            assert!(script.contains(
                "  $cleared = $true\n  try { Clear-Runner } catch { $cleared = $false; Write-Output \"error: $_; the run's directories are left for the next run\" }\n  if ($cleared) {\n    Remove-Tree $out\n    Remove-Tree $work\n  }\n"
            ));
            let cleanup =
                script.rsplit("} finally {\n  $ErrorActionPreference = 'Continue'").next().unwrap();
            assert!(
                cleanup.find("Unregister-ScheduledTask -TaskName $taskName").unwrap_or(0)
                    < cleanup.find("Clear-Runner").unwrap()
            );
        }
        // Linux: the crontab, then every process, round after round.
        let sh = SH_STOP_RUNNER;
        assert!(
            sh.find("crontab -r -u runner").unwrap() < sh.find("pkill -KILL -u runner").unwrap()
        );
        assert!(sh.contains("for round in $(seq 30); do"));
        assert!(sh.contains("echo \"error: processes of runner still run:"));
        let linux = linux_job(false);
        assert!(linux.contains(sh));
        assert!(linux.contains("\nstop_runner || exit\nrm -rf \"$work\"\n"));
        assert!(linux.contains("  if stop_runner; then\n    rm -rf \"$out\" \"$work\"\n  else\n"));
        // The bakes end the user's processes before root/SYSTEM copies or deletes its trees.
        let windows = bake(Os::Windows, &toolchain(), &source());
        let built =
            windows.find("Unregister-ScheduledTask -TaskName 'console-bake-build'").unwrap();
        let stopped = windows[built..].find("\nStop-Runner\n").unwrap() + built;
        assert!(stopped < windows.find("\nforeach ($pinned in @(").unwrap());
        let held = windows.find("Remove-Tree \"$checkDir\\held\"").unwrap();
        assert!(
            windows[..held].rfind("\nStop-Runner\n").unwrap()
                > windows.find("Start-RunnerTask 'console-run-check'").unwrap()
        );
        assert!(!windows.contains("Unregister-ScheduledTask -TaskName 'console-run-check'"));
        let linux = bake(Os::LinuxArm64, &toolchain(), &source());
        let built = linux.find("' build \"$bake\" 'xtask' 'vt'").unwrap();
        assert!(built < linux.find("\nstop_runner\n# The developer cache").unwrap());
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
        assert!(body.starts_with("$ErrorActionPreference = 'Stop'\n$ProgressPreference = 'SilentlyContinue'\nif ($true) {\n"));
        assert!(body.contains("foreach ($name in @([Environment]::GetEnvironmentVariables().Keys)) { [Environment]::SetEnvironmentVariable($name, $null) }"));
        assert!(
            windows_job(true, &["x"]).contains("\nif ($false) {\n  # The environment SYSTEM made")
        );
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
        let data = user_data(Os::Windows, true);
        let baked = bake(Os::Windows, &toolchain(), &source());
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
        let windows = bake(Os::Windows, &toolchain(), &source());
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
        let linux = bake(Os::LinuxArm64, &toolchain(), &source());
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
        let windows = bake(Os::Windows, &toolchain(), &source());
        assert!(!windows.contains("SetEnvironmentVariable"), "the machine Path is not changed");
        assert!(windows.contains("'C:\\r', '/inheritance:r', '/grant:r'"));
        assert!(windows.contains(
            "foreach ($entry in @($machinePath) + @('C:\\console', 'C:\\console\\tasks', \
             'C:\\console\\active', 'C:\\r', 'C:\\rust')) {"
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
        let linux = bake(Os::LinuxArm64, &toolchain(), &source());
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
             \\( ! -user root -o ! -group root -o \\( ! -type l -perm /022 \\) \\) -print -quit"
        ));
    }

    #[test]
    fn bakes_build_the_pinned_libraries_as_the_user_and_check_what_they_take() {
        let linux = bake(Os::LinuxArm64, &toolchain(), &source());
        no_placeholder_left(&linux);
        assert!(
            linux.contains("aws s3 cp 's3://bucket-1/bundles/bake-1.bundle' \"$bake/src.bundle\"")
        );
        assert!(linux.contains("== Console at abc1234:"));
        // The repository's code runs as runner only, into a staging directory.
        let user = linux
            .find("sudo -u runner -H env RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo")
            .unwrap();
        let fetch = linux.find("/opt/cargo/bin/cargo fetch --locked\n").unwrap();
        assert!(user < fetch);
        assert!(linux.contains(
            "CARGO_TERM_COLOR=never CONSOLE_DEV_CACHE=\"$bake/stage\" bash -euo pipefail -c '"
        ));
        assert!(linux.contains(
            "/opt/cargo/bin/cargo \"$@\"' build \"$bake\" 'xtask' 'vt' '--target' 'aarch64-unknown-linux-gnu' \
             '--target' 'x86_64-unknown-linux-gnu'\n"
        ));
        assert_eq!(linux.matches("/opt/cargo/bin/cargo fetch").count(), 1);
        // Root takes plain files and directories only, and checks each stamp.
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
        assert!(linux.contains(
            "cp --no-preserve=all \"$from/lib/$lib\" \"$to/lib/\"\n  cp -R --no-preserve=all \
             \"$from/include\" \"$from/console-vt.stamp\" \"$to/\""
        ));
        assert!(linux.contains(
            "echo \"$stamp  $to/console-vt.stamp\" | sha256sum --check --strict --quiet -"
        ));
        // GPUI's Linux dependencies are installed; the toolchain is root's before runner builds.
        assert!(
            linux.contains(&format!("--no-install-recommends {}\n", GPUI_LINUX_PACKAGES.join(" ")))
        );
        assert!(linux.find("chmod 1775 /opt/cargo").unwrap() < user);

        let windows = bake(Os::Windows, &toolchain(), &source());
        no_placeholder_left(&windows);
        let build =
            windows.split("$buildScript = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(build.contains("$env:CONSOLE_DEV_CACHE = \"$bake\\stage\""));
        assert!(build.contains("Invoke-Step $cargo @('fetch', '--locked')"));
        assert!(build.contains("Invoke-Step $cargo @('xtask', 'conpty')"));
        assert!(
            build.contains(
                "Invoke-Step $cargo @('xtask', 'vt', '--target', 'x86_64-pc-windows-msvc')"
            )
        );
        assert!(!build.lines().any(|line| line.starts_with("'@")));
        // SYSTEM runs none of it: the build is console-runner's task.
        let system_part = windows.replace(build, "");
        assert!(!system_part.contains("'xtask'") && !system_part.contains("'fetch', '--locked'"));
        assert!(windows.contains(
            "Start-RunnerTask 'console-bake-build' 'C:\\console\\tasks\\bake-build.ps1' 100"
        ));
        assert!(
            windows.contains("-User 'console-runner' -Password $password -RunLevel Limited -Force")
        );
        assert!(windows.contains("$buildLog = Open-RunFile \"$bake\\build.log\""));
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
        let stamp = sha256_hex(vt_pin::stamp_text("x86_64-pc-windows-msvc").as_bytes());
        assert!(windows.contains(&format!(
            "foreach ($library in @(,@('vt\\ghostty-vt-1.0.1-x86_64-pc-windows-msvc', '{stamp}', 'ghostty-vt-static.lib'))) {{"
        )));
        assert!(
            windows.contains("if ((Get-Sha256 \"$to\\console-vt.stamp\") -ne $library[1]) { throw")
        );
        assert!(windows.contains("$devCache = 'C:\\console-dev'\n"));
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
        let windows = bake(Os::Windows, &toolchain(), &source());
        // Each input method must be registered in the system, then it goes into the user's list.
        assert!(
            windows
                .contains("$key = 'HKLM:\\SOFTWARE\\Microsoft\\CTF\\TIP\\' + $id.Substring(0, 38)")
        );
        assert!(
            windows
                .contains("'HKLM:\\SYSTEM\\CurrentControlSet\\Control\\Keyboard Layouts\\' + $id")
        );
        let check =
            windows.split("$checkScript = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(check.contains("$languages = New-WinUserLanguageList -Language 'en-US'"));
        assert!(check.contains("Set-WinUserLanguageList -LanguageList $languages -Force"));
        for (tag, tip) in INPUT_METHODS {
            assert!(check.contains(&format!("@('{tag}', '{tip}')")), "{tag}");
        }
        assert!(windows.contains(
            "throw \"console-runner does not have the input method $($pair[1]) ($($pair[0]))\""
        ));
        assert!(check.contains("-Name 'ScreenSaveActive' -Value '0'"));
        assert!(check.contains("-Name 'ForegroundLockTimeout' -Value 0 -Type DWord"));
        assert!(check.contains("-Name 'DelegationConsole' -Value $conhost"));
        assert!(check.contains("-Name 'DelegationTerminal' -Value $conhost"));
        assert!(windows.contains("@('/change', 'monitor-timeout-ac', '0')"));
        assert!(windows.contains("-Name 'ShutdownReasonOn' -Value 0 -Type DWord"));
        // What a run may not do is tried by console-runner and checked by SYSTEM.
        for line in [
            "run file: append allowed",
            "run file: delete refused",
            "run file: rename refused",
            "run file: permission change refused",
            "run directory: permission change refused",
            "locked tree: junction True",
            "root link: junction True",
        ] {
            assert!(windows.contains(&format!("Test-Report '{line}'")), "{line}");
        }
        // The cleanup's attacks: a junction at the root of a tree, a process that outlives its
        // task holding a file open, and a scheduled task of the user's own.
        assert!(check.contains("mklink /j \"$dir\\root-link\" 'C:\\console\\canary'"));
        assert!(check.contains(
            "'ReadWrite', 'None'); Start-Sleep -Seconds 900\") -WindowStyle Hidden -PassThru"
        ));
        assert!(check.contains("Register-ScheduledTask -TaskName 'console-runner-own'"));
        assert!(windows.contains("throw 'no process of console-runner outlived the check task; the kill check proves nothing'"));
        assert!(
            windows.contains("throw 'the scheduled task console-runner made survived Stop-Runner'")
        );
        assert!(windows.contains("Remove-Tree \"$checkDir\\root-link\""));
        assert!(windows.contains("control: SYSTEM cannot list the locked tree"));
        assert!(windows.contains("if (-not (Test-Path -LiteralPath \"$canary\\keep.txt\") -or $canaryAfter -ne $canaryBefore)"));
        assert!(check.contains("mklink /j \"$tree\\sub\\link\" 'C:\\console\\canary'"));
        assert!(
            windows.contains(
                "Invoke-Native \"$system\\icacls.exe\" @($item, '/setowner', '*S-1-5-18')"
            )
        );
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
            let script = bake(os, &toolchain(), &source());
            no_placeholder_left(&script);
            let pins = pins::for_os(os);
            let mut all =
                vec![pins.aws_cli, pins.rustup_init, pins.nextest, pins.deny, pins.sccache];
            all.extend(pins.windows.into_iter().flatten());
            for d in all {
                assert!(script.contains(d.url), "{os:?}: {}", d.url);
                assert!(script.contains(d.sha256), "{os:?}: {}", d.name);
            }
            assert!(script.contains("1.97.1"));
            assert!(script.contains("rustfmt,clippy"));
            assert!(script.contains("aarch64-apple-darwin"));
        }
        let windows = bake(Os::Windows, &toolchain(), &source());
        assert!(windows.contains("'--add', 'Microsoft.VisualStudio.Component.VC.Tools.ARM64'"));
        assert!(windows.contains("EC2Launch.exe\" @('reset', '-c')"));
        assert!(windows.contains("New-LocalUser -Name 'console-runner'"));
        assert!(windows.contains("throw 'console-runner must not be an administrator'"));
        assert!(windows.contains("SeBatchLogonRight = *$sid"));
        assert!(windows.contains("throw 'console-runner does not run at Medium integrity'"));
        let linux = bake(Os::LinuxArm64, &toolchain(), &source());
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
    fn no_script_overrides_the_execution_policy_or_encodes_itself() {
        let cargo = args(&["check"]);
        let mut scripts = vec![];
        scripts.push(desktop_probe());
        scripts.push(desktop_job());
        for os in Os::ALL {
            scripts.push(user_data(os, false));
            scripts.push(user_data(os, true));
            scripts.push(bake(os, &toolchain(), &source()));
            for as_system in [false, true] {
                scripts.push(job(&Job {
                    os,
                    run_id: "r",
                    bucket: "b",
                    region: "x",
                    program: Program::Cargo,
                    cargo_args: &cargo,
                    prepare: &[],
                    as_system,
                    desktop: false,
                    timeout_minutes: 60,
                }));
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
            desktop: false,
            timeout_minutes: 30,
        })
    }

    #[test]
    fn a_direct_linux_job_runs_cargo_nextest_after_its_cargo_command() {
        let script = direct_job(Os::LinuxArm64, &["nextest", "run", "-p", "x"], &["xtask", "vt"]);
        no_placeholder_left(&script);
        assert!(script.contains("\ncargo_args=('nextest' 'run' '-p' 'x')\n"));
        assert!(script.contains("\nprepare_args=('xtask' 'vt')\n"));
        assert!(script.contains("\necho \"== cargo-nextest ${cargo_args[*]}\"\n"));
        assert!(script.contains(
            " timeout -k 60 \"$(left)\" /opt/cargo/bin/cargo-nextest \"${cargo_args[@]}\""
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
