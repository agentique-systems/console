//! The scripts that run on builders: user data (the self-destruct), the job of a run, and the
//! image bake. Linux scripts are bash, Windows scripts are Windows PowerShell 5.1 (what the SSM
//! document `AWS-RunPowerShellScript` and EC2Launch run).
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
//! | working directory of slot `k` | `/var/console/s<k>` | `C:\r\s<k>` |
//! | Rust | `/opt/rustup`, `/opt/cargo` | `C:\rust\rustup`, `C:\rust\cargo` |
//!
//! The working directory of a slot is the same path in every run, so `sccache` (whose Rust
//! cache keys include absolute paths) hits across runs; the lease on the slot keeps two runs
//! out of one directory.
//!
//! # Who runs the command
//!
//! SSM runs every script as root (Linux) or SYSTEM (Windows). The user's cargo command does not
//! run with those rights unless `--as-system` is given (meant for image and setup steps, on a
//! builder of its own):
//!
//! - **Linux:** the image has a user `runner` without sudo rights; the job runs
//!   `sudo -u runner -H env … cargo …`.
//! - **Windows:** the image has a standard local user `console-runner` (member of `Users` only,
//!   granted "Log on as a batch job"). For each run the SYSTEM part of the job generates a
//!   random password on the instance, sets it on the account, registers the slot's scheduled
//!   task for that user with that password and run level `Limited` ("run whether the user is
//!   logged on or not"), and starts it: an ordinary Medium-integrity batch logon with the
//!   user's own profile. The password exists only in that process's memory and in Task
//!   Scheduler's credential store; it is never printed, logged, or sent anywhere, and the task
//!   is unregistered when the run ends. A machine-wide mutex keeps a concurrent run from
//!   changing the password between another run's registration and its logon. (S4U tasks,
//!   which need no password, are refused with "Access is denied" when SYSTEM registers them for
//!   another user, with or without the batch right.) With `--as-system` the same script runs as
//!   a child process instead. No WMI, no token manipulation: Task Scheduler is the standard way
//!   for a service to start a program as another user. A later work package can give the same
//!   user an auto-logon desktop session for GUI tests (it then sets a password of its own).
//!
//! A run's command is `cargo <args>`, or with `--direct-nextest` `cargo-nextest <args>`
//! ([`Program`]), optionally after one `cargo` command (`--prepare`). Run directly,
//! `cargo-nextest` is the parent of the test processes: on Windows they are then not inside the
//! kill-on-close job that `cargo` puts around everything it starts and that forbids breakaway,
//! so a test can start a process detached the way the product does (spec §6.3, §6.8).
//!
//! Every job log starts with the identity it runs under (`id`, `whoami /user /groups`).
//! Compilations go through `sccache`, whose server runs the compiler: the user's runs and
//! `--as-system` runs use different server ports, so a SYSTEM server never compiles user code.
//!
//! # What the user's builds cannot touch
//!
//! The user's builds write to their toolchain (`/opt/cargo`, `C:\rust`: `CARGO_HOME`), their
//! run's directories, and their own profile. Nothing that root or SYSTEM runs or finds by name
//! is among them:
//!
//! - Root's part of a Linux job and the guard use the fixed [`LINUX_ROOT_PATH`]; the
//!   runner-owned `/opt/cargo/bin` is only in the PATH of the user's command.
//! - The SYSTEM part of a Windows job, the guard, and the bake call every program by its full
//!   path under `%SystemRoot%\System32` (or `Program Files`) and set a fixed system `Path`;
//!   `C:\rust\cargo\bin` is never on the machine Path.
//! - `C:\console` (guard, task scripts, markers) and `C:\r` have no inherited permissions:
//!   SYSTEM and Administrators full control, Users read and execute. Each run grants
//!   `console-runner` Modify on its own slot and output directories only.
//! - Each image bake fails if any directory on root's PATH, or on the Windows machine Path, or
//!   `C:\console`, `C:\console\tasks`, or `C:\r`, is writable by the runner or one of its
//!   token's groups (a missing directory counts as writable when its nearest existing parent
//!   is).
//! - The build's results (JUnit, benchmark JSON) are collected and uploaded by the user's own
//!   process. Root and SYSTEM upload nothing the user wrote: Linux root uploads only its own
//!   output directory, Windows SYSTEM reads only `job.log` and `exit-code` of the run, and only
//!   when they are plain files, not reparse points. Uploads use `--no-follow-symlinks`, and
//!   trees are deleted with `rm -rf` / `rmdir /s` (neither follows links).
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
//! A command stops at its timeout (the Linux `timeout` wrapper, the Windows task's time
//! limit); SSM's own limit is [`SSM_GRACE_SECS`] longer, so the job's cleanup always runs. SSM
//! restarts an instance whose script exits with 194 (Linux) or 3010 (Windows); jobs report
//! those statuses to SSM as 1 and keep the true status in their `exit-code` result file.

use anyhow::{Context as _, bail};

use super::{Os, pins};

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
/// fails if `runner` can write to any of them; `/opt/cargo/bin` (owned by `runner`) is only in
/// the PATH of the user's command.
pub const LINUX_ROOT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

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

/// User data: installs the guard (see "Self-destruct" in the module documentation). It holds
/// no instance-specific value, so an image baked from a builder carries a guard that is correct
/// for every instance launched from it.
pub fn user_data(os: Os) -> String {
    let values = [
        ("FALLBACK_MIN", MAX_LIFETIME_MINUTES.to_string()),
        ("IDLE_MIN", IDLE_MINUTES.to_string()),
        ("IDLE_SECS", (IDLE_MINUTES * 60).to_string()),
        ("MAX_JOB_MIN", MAX_JOB_MINUTES.to_string()),
        ("ROOT_PATH", LINUX_ROOT_PATH.to_string()),
    ];
    fill(if os.is_windows() { WINDOWS_USER_DATA } else { LINUX_USER_DATA }, &values)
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
    /// The program's name, as the job calls it (found on the user's `PATH`, which starts with
    /// the toolchain's `bin` directory).
    pub fn name(self) -> &'static str {
        match self {
            Program::Cargo => "cargo",
            Program::Nextest => "cargo-nextest",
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
    /// Leased working-directory slot.
    pub slot: u32,
    /// The program of the run's command.
    pub program: Program,
    /// Arguments of the program, checked with [`check_args`].
    pub cargo_args: &'a [String],
    /// Arguments of a `cargo` command run before it (empty: none), checked with
    /// [`check_args`].
    pub prepare: &'a [String],
    /// Run as root / SYSTEM instead of the builder's standard user.
    pub as_system: bool,
    /// The command timeout; on Windows also the limit of the user's scheduled task.
    pub timeout_minutes: u32,
}

/// The job script: fetch the bundle into the slot's fresh clone, ask nextest for JUnit, run
/// `cargo <args>` with sccache as the builder's standard user, upload the results, clean up,
/// and exit with cargo's status.
pub fn job(job: &Job<'_>) -> String {
    let cache_prefix = format!("cache/{}/", job.os.name());
    let sccache_port = if job.as_system { "4227" } else { "4226" };
    if job.os.is_windows() {
        let common = [
            ("RUN", ps_quote(job.run_id)),
            ("WORK", ps_quote(&format!(r"C:\r\s{}", job.slot))),
            ("OUT", ps_quote(&format!(r"C:\r\out-{}", job.run_id))),
        ];
        let mut body_values = common.to_vec();
        body_values.extend([
            ("BUCKET", ps_quote(job.bucket)),
            ("REGION", ps_quote(job.region)),
            ("CACHE_PREFIX", ps_quote(&cache_prefix)),
            ("SCCACHE_PORT", ps_quote(sccache_port)),
            ("CARGO_ARGS", ps_array(job.cargo_args)),
            ("PREPARE_ARGS", ps_array(job.prepare)),
            ("PROGRAM", ps_quote(job.program.name())),
            ("PROGRAM_NAME", job.program.name().to_string()),
        ]);
        let mut values = common.to_vec();
        values.extend([
            ("SLOT", job.slot.to_string()),
            ("AS_SYSTEM", if job.as_system { "$true" } else { "$false" }.to_string()),
            ("TIMEOUT_MIN", job.timeout_minutes.to_string()),
            ("BODY", fill(WINDOWS_JOB_BODY, &body_values)),
        ]);
        fill(WINDOWS_JOB, &values)
    } else {
        let quoted: Vec<String> = job.cargo_args.iter().map(|a| sh_quote(a)).collect();
        let prepare: Vec<String> = job.prepare.iter().map(|a| sh_quote(a)).collect();
        let as_user = if job.as_system { "" } else { "sudo -u runner -H" };
        let values = [
            ("RUN", sh_quote(job.run_id)),
            ("BUCKET", sh_quote(job.bucket)),
            ("REGION", sh_quote(job.region)),
            ("CACHE_PREFIX", sh_quote(&cache_prefix)),
            ("SCCACHE_PORT", sccache_port.to_string()),
            ("WORK", sh_quote(&format!("/var/console/s{}", job.slot))),
            ("AS_USER", as_user.to_string()),
            ("ROOT_PATH", LINUX_ROOT_PATH.to_string()),
            ("TIMEOUT_SECS", (u64::from(job.timeout_minutes) * 60).to_string()),
            ("CARGO_ARGS", quoted.join(" ")),
            ("PREPARE_ARGS", prepare.join(" ")),
            ("PROGRAM", job.program.name().to_string()),
        ];
        wrap_bash(&format!("job-{}", job.run_id), &fill(LINUX_JOB, &values))
    }
}

/// The image bake: installs the pinned tools and leaves the instance ready for `create-image`.
pub fn bake(os: Os, toolchain: &Toolchain) -> String {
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
    ];
    match pins.windows {
        Some([git, pwsh, vs]) => {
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
            values.extend([
                ("ROOT_PATH", LINUX_ROOT_PATH.to_string()),
                ("CROSS_PACKAGES", cross_packages.to_string()),
                ("CROSS_GCC", cross_gcc.to_string()),
                ("CROSS_TARGET", cross_target.to_string()),
                ("RUSTUP_ARGS", quoted.join(" ")),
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
$shutdown = "$env:SystemRoot\System32\shutdown.exe"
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
if ($now -ge $deadline) { & $shutdown /s /f /t 0 /c 'console builder: lifetime reached'; exit 0 }
$busy = @(Get-ChildItem -Path 'C:\console\active' -File -ErrorAction SilentlyContinue | Where-Object { $_.LastWriteTimeUtc -gt $now.AddMinutes(-@MAX_JOB_MIN@) })
if ($busy.Count -gt 0) { exit 0 }
$last = $boot
$marker = Get-Item -Path 'C:\console\last-activity' -ErrorAction SilentlyContinue
if ($marker -and $marker.LastWriteTimeUtc -gt $last) { $last = $marker.LastWriteTimeUtc }
if (($now - $last).TotalSeconds -ge @IDLE_SECS@) { & $shutdown /s /f /t 0 /c 'console builder: idle' }
'@
Set-Content -Path 'C:\console\guard.ps1' -Value $guard -Encoding ASCII
$action = New-ScheduledTaskAction -Execute "$system\WindowsPowerShell\v1.0\powershell.exe" -Argument '-NonInteractive -File C:\console\guard.ps1'
# A repetition without a duration repeats indefinitely; the startup trigger reuses it.
$every = New-ScheduledTaskTrigger -Once -At (Get-Date).AddMinutes(1) -RepetitionInterval (New-TimeSpan -Minutes 1)
$startup = New-ScheduledTaskTrigger -AtStartup
$startup.Repetition = $every.Repetition
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes 5) -MultipleInstances IgnoreNew -StartWhenAvailable
Register-ScheduledTask -TaskName 'console-guard' -Action $action -Trigger @($every, $startup) -Settings $settings -User 'SYSTEM' -RunLevel Highest -Force | Out-Null
</powershell>
"##;

const LINUX_JOB: &str = r##"set -uo pipefail
# One output stream: SSM logs stdout and stderr separately, which would reorder lines.
exec 2>&1
export HOME=/root
# Root's part uses system tools only; the runner-owned /opt/cargo/bin is only in build_env.
export PATH=@ROOT_PATH@
run=@RUN@
bucket=@BUCKET@
work=@WORK@
out="/var/console/out-$run"
# The user's command runs as `runner` (no sudo rights) unless --as-system: an empty prefix.
as_user=(@AS_USER@)
build_env=(env RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:@ROOT_PATH@
  CARGO_TERM_COLOR=never CARGO_INCREMENTAL=0 RUSTC_WRAPPER=sccache
  SCCACHE_BUCKET=@BUCKET@ SCCACHE_REGION=@REGION@ SCCACHE_S3_KEY_PREFIX=@CACHE_PREFIX@
  SCCACHE_S3_USE_SSL=true SCCACHE_SERVER_PORT=@SCCACHE_PORT@)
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
code=1
mkdir -p /var/console/active "$out"
touch "/var/console/active/$run" /var/console/last-activity
finish() {
  local status=$?
  echo "$code" > "$out/exit-code"
  "${as_user[@]}" "${build_env[@]}" sccache --show-stats > "$out/sccache.txt" 2>&1
  "${as_user[@]}" "${build_env[@]}" bash -c "$collect" collect "$work" "s3://$bucket/results/$run/" \
    || echo "warning: uploading the build results failed"
  # Root's own files only: the log, the status, the cache statistics.
  aws s3 cp "$out" "s3://$bucket/results/$run/" --recursive --no-follow-symlinks --only-show-errors \
    || echo "warning: uploading the results failed"
  cd /
  rm -rf "$out" "$work" "/var/console/active/$run"
  touch /var/console/last-activity
  # SSM reboots the instance when a script exits with 194; the true status is in exit-code.
  if [ "$status" -eq 194 ]; then echo "note: exit status 194 is reported to SSM as 1"; exit 1; fi
}
trap finish EXIT
echo "== identity"
"${as_user[@]}" id
echo "== fetch $run"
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
  "${as_user[@]}" "${build_env[@]}" timeout -k 60 "$(left)" cargo "${prepare_args[@]}" 2>&1 \
    | tee "$out/prepare.log"
  code=${PIPESTATUS[0]}
  if [ "$code" -ne 0 ]; then echo "== cargo exited with $code"; exit "$code"; fi
fi
echo "== @PROGRAM@ ${cargo_args[*]}"
started=$(date +%s)
"${as_user[@]}" "${build_env[@]}" timeout -k 60 "$(left)" @PROGRAM@ "${cargo_args[@]}" 2>&1 \
  | tee "$out/cargo.log"
code=${PIPESTATUS[0]}
echo "== @PROGRAM@ exited with $code after $(( $(date +%s) - started )) s"
exit "$code"
"##;

/// The SYSTEM part of a Windows job: markers, a clean slot, the user's scheduled task (or a
/// child process with `--as-system`), the log stream, and the cleanup, which also unregisters
/// the task and so drops its stored password. It calls programs by full path only, gives
/// `console-runner` Modify on this run's two directories only, and reads only `job.log` and
/// `exit-code` from them, never through a reparse point.
const WINDOWS_JOB: &str = r##"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false } catch { }
$system = "$env:SystemRoot\System32"
$env:Path = "$system;$env:SystemRoot;$system\WindowsPowerShell\v1.0"
$powershell = "$system\WindowsPowerShell\v1.0\powershell.exe"
$run = @RUN@
$work = @WORK@
$out = @OUT@
$slot = @SLOT@
$asSystem = @AS_SYSTEM@
$timeoutMinutes = @TIMEOUT_MIN@
$taskScript = "C:\console\tasks\task-$slot.ps1"
$taskName = "console-run-$slot"
$log = Join-Path $out 'job.log'
$exitFile = Join-Path $out 'exit-code'
$body = @'
@BODY@
'@
function Remove-Tree([string]$Path) {
  # cmd's rmdir deletes junctions and symbolic links without following them.
  if (Test-Path -LiteralPath $Path) { & "$system\cmd.exe" /d /c rmdir /s /q $Path }
}
function Test-PlainFile([string]$Path) {
  # A file the user's task wrote, read only when it is a plain file, not a reparse point.
  $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
  return ($item -and -not $item.PSIsContainer -and -not ($item.Attributes -band [IO.FileAttributes]::ReparsePoint))
}
$position = 0
function Show-Log([bool]$All) {
  if (-not (Test-PlainFile $log)) { return }
  $stream = New-Object System.IO.FileStream($log, 'Open', 'Read', 'ReadWrite')
  try {
    $length = $stream.Length
    if ($length -le $script:position) { return }
    $buffer = New-Object byte[] ($length - $script:position)
    $null = $stream.Seek($script:position, 'Begin')
    $read = $stream.Read($buffer, 0, $buffer.Length)
    if ($read -le 0) { return }
    $end = $read
    if (-not $All) { $end = [Array]::LastIndexOf($buffer, [byte]10, $read - 1) + 1 }
    if ($end -gt 0) {
      Write-Output ([System.Text.Encoding]::UTF8.GetString($buffer, 0, $end).TrimEnd("`r", "`n"))
      $script:position += $end
    }
  } finally { $stream.Dispose() }
}
New-Item -ItemType Directory -Force -Path 'C:\console\active', 'C:\console\tasks' | Out-Null
New-Item -ItemType File -Force -Path "C:\console\active\$run" | Out-Null
Set-Content -Path 'C:\console\last-activity' -Value $run
$code = 1
$process = $null
try {
  Remove-Tree $work
  Remove-Tree $out
  New-Item -ItemType Directory -Force -Path $work, $out | Out-Null
  Set-Content -Path $taskScript -Value $body -Encoding UTF8
  if ($asSystem) {
    Write-Output '== running as SYSTEM (--as-system)'
    $process = Start-Process -FilePath $powershell -ArgumentList @('-NonInteractive', '-File', $taskScript) -WindowStyle Hidden -PassThru
    $null = $process.Handle
    $running = { -not $process.HasExited }
  } else {
    Write-Output '== running as console-runner (standard user, scheduled task, run level Limited)'
    foreach ($dir in @($work, $out)) {
      # The user owns the run's two directories (git refuses a repository the user does not
      # own) and may change what is in them; nothing else.
      & "$system\icacls.exe" $dir /grant 'console-runner:(OI)(CI)M' | Out-Null
      if ($LASTEXITCODE -ne 0) { throw "icacls /grant $dir exited with $LASTEXITCODE" }
      & "$system\icacls.exe" $dir /setowner 'console-runner' | Out-Null
      if ($LASTEXITCODE -ne 0) { throw "icacls /setowner $dir exited with $LASTEXITCODE" }
    }
    $action = New-ScheduledTaskAction -Execute $powershell -Argument "-NonInteractive -File $taskScript"
    $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes $timeoutMinutes) -MultipleInstances IgnoreNew
    $running = { (Get-ScheduledTask -TaskName $taskName).State -eq 'Running' }
    # One run at a time from a new password to its task's logon (see the module documentation).
    $mutex = New-Object System.Threading.Mutex($false, 'Global\console-runner-logon')
    try { $null = $mutex.WaitOne() } catch [System.Threading.AbandonedMutexException] { }
    try {
      $bytes = New-Object byte[] 24
      $rng = New-Object System.Security.Cryptography.RNGCryptoServiceProvider
      $rng.GetBytes($bytes)
      $rng.Dispose()
      $password = [Convert]::ToBase64String($bytes) + 'aA1!'
      Set-LocalUser -Name 'console-runner' -Password (ConvertTo-SecureString -String $password -AsPlainText -Force)
      Register-ScheduledTask -TaskName $taskName -Action $action -Settings $settings -User 'console-runner' -Password $password -RunLevel Limited -Force | Out-Null
      Remove-Variable -Name password, bytes
      Start-ScheduledTask -TaskName $taskName
      $deadline = (Get-Date).AddSeconds(60)
      while (-not (& $running) -and -not (Test-Path $exitFile) -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 500 }
    } finally {
      $mutex.ReleaseMutex()
      $mutex.Dispose()
    }
  }
  $started = Get-Date
  while ($true) {
    $finished = (Test-Path $exitFile) -and -not (& $running)
    Show-Log $false
    if ($finished) { break }
    if (-not (& $running) -and ((Get-Date) - $started).TotalSeconds -gt 60) {
      Show-Log $true
      if (-not (Test-Path $exitFile)) {
        if ($asSystem) { $result = $process.ExitCode } else { $result = (Get-ScheduledTaskInfo -TaskName $taskName).LastTaskResult }
        Write-Output ("error: the job stopped without an exit code (result 0x{0:X8})" -f $result)
        break
      }
    }
    Start-Sleep -Seconds 2
  }
  Show-Log $true
  if (Test-PlainFile $exitFile) { $code = [int]((Get-Content -LiteralPath $exitFile -Raw).Trim()) }
} catch {
  Write-Output "error: $_"
} finally {
  $ErrorActionPreference = 'Continue'
  if ($asSystem) {
    if ($process -and -not $process.HasExited) { $process.Kill() }
  } else {
    # The task, and with it the stored password, goes with the run.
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
  Remove-Tree $out
  Remove-Tree $work
  Remove-Item -Force -Path $taskScript, "C:\console\active\$run" -ErrorAction SilentlyContinue
  Set-Content -Path 'C:\console\last-activity' -Value $run
}
# SSM restarts the instance when a script exits with 3010; the true status is in exit-code.
if ($code -eq 3010) { Write-Output 'note: exit status 3010 is reported to SSM as 1'; exit 1 }
exit $code
"##;

/// The part of a Windows job that runs as `console-runner` (or as SYSTEM with `--as-system`):
/// identity, fetch, clone, cargo, and collecting and uploading the results. It writes
/// everything to `job.log`; its status goes to `exit-code`, which together with the task's
/// end tells the SYSTEM part that it is done.
const WINDOWS_JOB_BODY: &str = r##"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$aws = 'C:\Program Files\Amazon\AWSCLIV2\aws.exe'
$env:RUSTUP_HOME = 'C:\rust\rustup'
$env:CARGO_HOME = 'C:\rust\cargo'
$env:Path = 'C:\rust\cargo\bin;C:\Program Files\Git\cmd;C:\Program Files\Amazon\AWSCLIV2;' + $env:Path
$env:CARGO_TERM_COLOR = 'never'
$env:CARGO_INCREMENTAL = '0'
$env:RUSTC_WRAPPER = 'sccache'
$env:SCCACHE_BUCKET = @BUCKET@
$env:SCCACHE_REGION = @REGION@
$env:SCCACHE_S3_KEY_PREFIX = @CACHE_PREFIX@
$env:SCCACHE_S3_USE_SSL = 'true'
$env:SCCACHE_SERVER_PORT = @SCCACHE_PORT@
$run = @RUN@
$bucket = @BUCKET@
$work = @WORK@
$out = @OUT@
$log = New-Object System.IO.StreamWriter("$out\job.log", $true, (New-Object System.Text.UTF8Encoding $false))
$log.AutoFlush = $true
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
  Invoke-Step 'git' @('init', '-q', $work)
  Invoke-Step 'git' @('-C', $work, '-c', 'core.autocrlf=false', 'fetch', '-q', "$out\src.bundle", 'HEAD')
  Invoke-Step 'git' @('-C', $work, '-c', 'core.autocrlf=false', '-c', 'advice.detachedHead=false', 'checkout', '-q', '--detach', 'FETCH_HEAD')
  Remove-Item -Force -Path "$out\src.bundle"
  Set-Location -Path $work
  Invoke-Step 'git' @('log', '-1', '--format=== commit %h')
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
    $code = Invoke-Logged 'cargo' $prepareArgs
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
  Set-Location -Path 'C:\'
  Copy-Results 'nextest' 'junit.xml'
  Copy-Results 'criterion' '*.json'
  & sccache --show-stats 2>&1 | ForEach-Object { if ($_ -is [System.Management.Automation.ErrorRecord]) { $_.Exception.Message } else { "$_" } } | Set-Content -Path "$out\sccache.txt" -Encoding ASCII
  Set-Content -Path "$out\exit-code" -Value $code -Encoding ASCII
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
echo "== apt packages"
apt-get -o DPkg::Lock::Timeout=600 update -q
apt-get -o DPkg::Lock::Timeout=600 install -y -q --no-install-recommends \
  build-essential pkg-config git bash zsh fish unzip curl ca-certificates musl-tools \
  @CROSS_PACKAGES@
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
echo "== user runner (no sudo rights); owns the toolchain so that its builds can use it"
id runner > /dev/null 2>&1 || useradd --create-home --shell /bin/bash runner
chown -R runner:runner /opt/rustup /opt/cargo
id runner
echo "== root's PATH (jobs, guard): no directory that runner can write or create"
# Positive control: runner owns /opt/cargo/bin, so the same test must find it writable.
sudo -u runner test -w /opt/cargo/bin || { echo "the check does not detect runner's access"; exit 1; }
echo "control: /opt/cargo/bin is writable by runner (as intended) and detected"
for dir in $(echo '@ROOT_PATH@' | tr ':' ' '); do
  probe=$dir
  while [ ! -e "$probe" ]; do probe=$(dirname "$probe"); done
  if [ "$(stat -L -c %U "$probe")" != root ] || sudo -u runner test -w "$probe"; then
    echo "unsafe: runner can write $probe (on root's PATH as $dir)"
    exit 1
  fi
  echo "ok: $dir ($probe: owner root, not writable by runner)"
done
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
function Invoke-Native([string]$File, [string[]]$Arguments) {
  $ErrorActionPreference = 'Continue'
  $global:LASTEXITCODE = 1
  & $File @Arguments 2>&1 | ForEach-Object { if ($_ -is [System.Management.Automation.ErrorRecord]) { $_.Exception.Message } else { "$_" } }
  if ($LASTEXITCODE -ne 0) { throw "$File exited with $LASTEXITCODE" }
}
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
  $bytes = New-Object byte[] 24
  $rng = New-Object System.Security.Cryptography.RNGCryptoServiceProvider
  $rng.GetBytes($bytes)
  $rng.Dispose()
  $secret = ConvertTo-SecureString -String ([Convert]::ToBase64String($bytes) + 'aA1!') -AsPlainText -Force
  New-LocalUser -Name 'console-runner' -Password $secret -PasswordNeverExpires -AccountNeverExpires -Description 'Console builds and tests (standard user)' | Out-Null
  Remove-Variable -Name secret, bytes
}
$users = @(Get-LocalGroupMember -Group 'Users' | ForEach-Object { $_.Name })
if ($users -notcontains "$env:COMPUTERNAME\console-runner") { Add-LocalGroupMember -Group 'Users' -Member 'console-runner' }
$admins = @(Get-LocalGroupMember -Group 'Administrators' | ForEach-Object { $_.Name })
if ($admins -contains "$env:COMPUTERNAME\console-runner") { throw 'console-runner must not be an administrator' }
# C:\r holds the runs' directories; each run grants console-runner Modify on its own two only.
New-Item -ItemType Directory -Force -Path 'C:\r' | Out-Null
Invoke-Native "$system\icacls.exe" @('C:\r', '/inheritance:r', '/grant:r', '*S-1-5-18:(OI)(CI)F', '*S-1-5-32-544:(OI)(CI)F', '*S-1-5-32-545:(OI)(CI)RX')
# The toolchain and its caches (CARGO_HOME) belong to the user's builds; SYSTEM never runs them
# from a builder a user's build has run on.
Invoke-Native "$system\icacls.exe" @('C:\rust', '/grant', 'console-runner:(OI)(CI)M')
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
Write-Output '== console-runner check (password task, run level Limited: what every run does)'
$checkDir = 'C:\r\check'
New-Item -ItemType Directory -Force -Path $checkDir | Out-Null
Invoke-Native "$system\icacls.exe" @($checkDir, '/grant', 'console-runner:(OI)(CI)M') | Out-Null
Set-Content -Path 'C:\console\tasks\check.ps1' -Encoding ASCII -Value '& "$env:SystemRoot\System32\whoami.exe" /user /groups | Out-File -FilePath C:\r\check\check.txt -Encoding ascii; "profile: $env:USERPROFILE" | Out-File -FilePath C:\r\check\check.txt -Append -Encoding ascii'
$action = New-ScheduledTaskAction -Execute "$system\WindowsPowerShell\v1.0\powershell.exe" -Argument '-NonInteractive -File C:\console\tasks\check.ps1'
$bytes = New-Object byte[] 24
$rng = New-Object System.Security.Cryptography.RNGCryptoServiceProvider
$rng.GetBytes($bytes)
$rng.Dispose()
$password = [Convert]::ToBase64String($bytes) + 'aA1!'
Set-LocalUser -Name 'console-runner' -Password (ConvertTo-SecureString -String $password -AsPlainText -Force)
Register-ScheduledTask -TaskName 'console-run-check' -Action $action -User 'console-runner' -Password $password -RunLevel Limited -Force | Out-Null
Remove-Variable -Name password, bytes
Start-ScheduledTask -TaskName 'console-run-check'
$deadline = (Get-Date).AddMinutes(5)
while (-not (Test-Path "$checkDir\check.txt") -or (Get-ScheduledTask -TaskName 'console-run-check').State -eq 'Running') {
  if ((Get-Date) -gt $deadline) {
    throw ('the console-runner check did not finish; task result 0x{0:X8}' -f (Get-ScheduledTaskInfo -TaskName 'console-run-check').LastTaskResult)
  }
  Start-Sleep -Seconds 2
}
Get-Content -Path "$checkDir\check.txt"
if (-not (Select-String -Path "$checkDir\check.txt" -Pattern 'Medium Mandatory Level' -SimpleMatch -Quiet)) { throw 'console-runner does not run at Medium integrity' }
if (Select-String -Path "$checkDir\check.txt" -Pattern 'BUILTIN\Administrators' -SimpleMatch -Quiet) { throw 'console-runner has administrator rights' }
Unregister-ScheduledTask -TaskName 'console-run-check' -Confirm:$false
Invoke-Native "$system\cmd.exe" @('/d', '/c', 'rmdir', '/s', '/q', $checkDir)
Remove-Item -Force -Path 'C:\console\tasks\check.ps1'
Write-Output '== nothing SYSTEM runs or finds by name is writable by console-runner'
# The SIDs in console-runner's batch-logon token: the user and its groups.
$tokenSids = @($sid, 'S-1-1-0', 'S-1-5-32-545', 'S-1-5-3', 'S-1-5-4', 'S-1-5-11', 'S-1-5-15', 'S-1-5-113', 'S-1-2-0', 'S-1-2-1')
# Create files, create folders, delete children, delete, change permissions, take ownership,
# generic write, generic all.
$writeMask = 0x2 -bor 0x4 -bor 0x40 -bor 0x10000 -bor 0x40000 -bor 0x80000 -bor 0x40000000 -bor 0x10000000
function Test-Writable([string]$Path) {
  # A missing directory is as dangerous as a writable one if the user could create it.
  $probe = $Path
  while (-not (Test-Path -LiteralPath $probe)) { $probe = Split-Path -Parent $probe; if (-not $probe) { return $true } }
  foreach ($rule in (Get-Acl -LiteralPath $probe).Access) {
    if ($rule.AccessControlType -ne 'Allow') { continue }
    if ($rule.PropagationFlags -band [Security.AccessControl.PropagationFlags]::InheritOnly) { continue }
    try { $ruleSid = $rule.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value } catch { continue }
    if (($tokenSids -contains $ruleSid) -and (([int64]$rule.FileSystemRights) -band $writeMask)) { return $true }
  }
  return $false
}
# Positive control: C:\rust is meant to be writable by console-runner, so the check must say so.
if (-not (Test-Writable $cargoBin)) { throw "the writability check does not detect console-runner's access to $cargoBin" }
Write-Output "control: $cargoBin is writable by console-runner (as intended) and detected"
$unsafe = @()
$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine') -split ';' | Where-Object { $_.Trim() }
foreach ($entry in @($machinePath) + @('C:\console', 'C:\console\tasks', 'C:\r')) {
  $dir = [Environment]::ExpandEnvironmentVariables($entry.Trim()).TrimEnd('\')
  if (Test-Writable $dir) { $unsafe += $dir; Write-Output "unsafe: $dir" } else { Write-Output "ok: $dir" }
}
if (($machinePath | ForEach-Object { $_.Trim().TrimEnd('\') }) -contains $cargoBin) { $unsafe += "$cargoBin on the machine Path" }
if ($unsafe.Count -gt 0) { throw ('writable by console-runner or its groups: ' + ($unsafe -join ', ')) }
Write-Output '== EC2Launch reset (user data runs again on instances launched from the image)'
Invoke-Native "$env:ProgramFiles\Amazon\EC2Launch\EC2Launch.exe" @('reset', '-c')
Invoke-Native "$system\cmd.exe" @('/d', '/c', 'rmdir', '/s', '/q', $dl)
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
        let linux = user_data(Os::LinuxArm64);
        assert!(linux.starts_with("#!/bin/bash\n"));
        assert!(linux.contains("systemctl enable --now console-guard.timer"));
        assert!(linux.contains("/etc/systemd/system/console-guard.timer"));
        assert!(linux.contains("latest/meta-data/tags/instance/ExpiresAt"));
        assert!(linux.contains("deadline=$(( boot + 180 * 60 ))"));
        assert!(linux.contains("-ge 1200 ]"));
        assert!(linux.contains("find /var/console/active -type f -mmin -165"));
        assert!(!linux.contains("shutdown -h +"), "no in-memory timer");
        no_placeholder_left(&linux);

        let windows = user_data(Os::Windows);
        assert!(windows.starts_with("<powershell>\n") && windows.ends_with("</powershell>\n"));
        assert!(windows.contains("$startup = New-ScheduledTaskTrigger -AtStartup"));
        assert!(windows.contains("$startup.Repetition = $every.Repetition"));
        assert!(!windows.contains("RepetitionDuration"), "the repetition has no end");
        assert!(windows.contains("-Trigger @($every, $startup)"));
        assert!(windows.contains("latest/meta-data/tags/instance/ExpiresAt"));
        assert!(windows.contains("$deadline = $boot.AddMinutes(180)"));
        assert!(windows.contains("-ge 1200)"));
        assert!(windows.contains("$now.AddMinutes(-165)"));
        assert!(!windows.contains("/t 10800"), "no in-memory timer");
        no_placeholder_left(&windows);

        // Nothing depends on the launch, so an image baked from a builder carries a correct guard.
        assert_eq!(user_data(Os::LinuxArm64), linux);
        assert!(!linux.contains("2026") && !windows.contains("2026"));
    }

    #[test]
    fn the_guard_deadline_is_the_earlier_of_the_tag_and_boot_plus_the_maximum_lifetime() {
        let linux = user_data(Os::LinuxArm64);
        assert!(linux.contains("deadline=$(( boot + 180 * 60 ))"));
        assert!(linux.contains("if [ \"$tagged\" -lt \"$deadline\" ]; then deadline=$tagged; fi"));
        let windows = user_data(Os::Windows);
        assert!(windows.contains("$deadline = $boot.AddMinutes(180)"));
        assert!(windows.contains("if ($tagged -lt $deadline) { $deadline = $tagged }"));
    }

    #[test]
    fn the_guard_uses_system_programs_by_full_path_or_a_fixed_path() {
        let linux = user_data(Os::LinuxArm64);
        assert_eq!(linux.matches(&format!("export PATH={LINUX_ROOT_PATH}\n")).count(), 2);
        assert!(!linux.contains("/opt/cargo"));
        let windows = user_data(Os::Windows);
        assert!(windows.contains("$shutdown = \"$env:SystemRoot\\System32\\shutdown.exe\""));
        assert!(windows.contains("-Execute \"$system\\WindowsPowerShell\\v1.0\\powershell.exe\""));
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
            slot: 0,
            program: Program::Cargo,
            cargo_args: &args(cargo),
            prepare: &[],
            as_system,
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
            slot: 1,
            program: Program::Cargo,
            cargo_args: &args(cargo),
            prepare: &[],
            as_system,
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
        assert!(script.contains(" cargo \"${cargo_args[@]}\" 2>&1 \\\n  | tee"));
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

    #[test]
    fn the_linux_job_runs_quoted_cargo_arguments_as_runner_in_its_slot() {
        let script = linux_job(false);
        no_placeholder_left(&script);
        assert!(script.starts_with("mkdir -p /var/console\ncat > /var/console/job-20261115"));
        assert!(script.ends_with("exec bash /var/console/job-20261115-190405-ab12.sh\n"));
        assert_eq!(script.matches("\nCONSOLE_SCRIPT_EOF\n").count(), 1);
        assert!(script.contains("\nas_user=(sudo -u runner -H)\n"));
        assert!(script.contains("\ncargo_args=('nextest' 'run' '-E' 'test(it'\\''s)')\n"));
        assert!(script.contains("\n\"${as_user[@]}\" id\n"));
        assert!(script.contains("chown -R runner:runner \"$work\""));
        assert!(script.contains("work='/var/console/s0'"));
        assert!(script.contains("SCCACHE_S3_KEY_PREFIX='cache/linux-arm64/'"));
        assert!(script.contains("SCCACHE_SERVER_PORT=4226"));
        assert!(script.contains("--recursive --no-follow-symlinks"));
        assert!(script.contains("if [ \"$status\" -eq 194 ]; then"));
        assert!(script.contains("trap finish EXIT"));
        // The command timeout (60 minutes here) bounds both commands; SSM's own limit is longer.
        assert!(script.contains("\ndeadline=$(( $(date +%s) + 3600 ))\n"));
        assert!(script.contains(" timeout -k 60 \"$(left)\" cargo \"${cargo_args[@]}\""));
        assert!(script.contains("\nprepare_args=()\n"), "no command before cargo");
    }

    #[test]
    fn root_never_runs_runner_owned_programs_or_follows_runner_made_links() {
        let script = linux_job(false);
        // Root's PATH is the fixed system PATH; /opt/cargo/bin appears only in build_env.
        assert!(script.contains(&format!("\nexport PATH={LINUX_ROOT_PATH}\n")));
        assert!(!LINUX_ROOT_PATH.contains("/opt"));
        let code = script.lines().filter(|l| !l.trim_start().starts_with('#'));
        assert_eq!(code.filter(|l| l.contains("/opt/cargo/bin")).count(), 1);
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
        assert!(script.contains("$work = 'C:\\r\\s1'"));
        assert!(script.contains("$out = 'C:\\r\\out-r1'"));
        assert!(script.contains("$asSystem = $false\n"));
        assert!(
            script.contains("-User 'console-runner' -Password $password -RunLevel Limited -Force")
        );
        assert!(script.contains("Remove-Variable -Name password, bytes"));
        assert!(
            script.contains(
                "New-Object System.Threading.Mutex($false, 'Global\\console-runner-logon')"
            )
        );
        // The password is made on the instance: no value travels in the script.
        assert!(script.contains("$password = [Convert]::ToBase64String($bytes) + 'aA1!'"));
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
        let bake = bake(Os::Windows, &toolchain());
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
        assert!(wrapper.contains("$taskScript = \"C:\\console\\tasks\\task-$slot.ps1\""));
        // console-runner owns and may modify this run's two directories, and nothing else.
        assert!(
            wrapper.contains("& \"$system\\icacls.exe\" $dir /grant 'console-runner:(OI)(CI)M'")
        );
        assert!(wrapper.contains("& \"$system\\icacls.exe\" $dir /setowner 'console-runner'"));
        assert!(wrapper.contains("foreach ($dir in @($work, $out)) {"));
        // Files the user's task wrote are read only as plain files.
        assert!(wrapper.contains("if (-not (Test-PlainFile $log)) { return }"));
        assert!(wrapper.contains("if (Test-PlainFile $exitFile) {"));
    }

    #[test]
    fn bakes_lock_down_what_system_and_root_use_and_check_it() {
        let windows = bake(Os::Windows, &toolchain());
        assert!(!windows.contains("SetEnvironmentVariable"), "the machine Path is not changed");
        assert!(windows.contains("'C:\\r', '/inheritance:r', '/grant:r'"));
        assert!(windows.contains(
            "foreach ($entry in @($machinePath) + @('C:\\console', 'C:\\console\\tasks', 'C:\\r'))"
        ));
        assert!(windows.contains("throw ('writable by console-runner or its groups: '"));
        // The check proves it can see a writable directory before it trusts a clean result.
        assert!(windows.contains("if (-not (Test-Writable $cargoBin)) { throw"));
        for bare in [
            "Invoke-Native 'icacls.exe'",
            "Invoke-Native 'tar.exe'",
            "Invoke-Native 'cargo'",
            "'msiexec.exe'",
        ] {
            assert!(!windows.contains(bare), "bare call {bare} in the Windows bake");
        }
        let linux = bake(Os::LinuxArm64, &toolchain());
        assert!(
            linux.contains(&format!("for dir in $(echo '{LINUX_ROOT_PATH}' | tr ':' ' '); do"))
        );
        assert!(linux.contains("sudo -u runner test -w \"$probe\""));
        assert!(linux.contains("sudo -u runner test -w /opt/cargo/bin || {"));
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
        assert!(script.contains("$code = Invoke-Logged 'cargo' $cargoArgs"));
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
            let script = bake(os, &toolchain());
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
        let windows = bake(Os::Windows, &toolchain());
        assert!(windows.contains("'--add', 'Microsoft.VisualStudio.Component.VC.Tools.ARM64'"));
        assert!(windows.contains("EC2Launch.exe\" @('reset', '-c')"));
        assert!(windows.contains("New-LocalUser -Name 'console-runner'"));
        assert!(windows.contains("throw 'console-runner must not be an administrator'"));
        assert!(windows.contains("SeBatchLogonRight = *$sid"));
        assert!(windows.contains("throw 'console-runner does not run at Medium integrity'"));
        let linux = bake(Os::LinuxArm64, &toolchain());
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
        for os in Os::ALL {
            scripts.push(user_data(os));
            scripts.push(bake(os, &toolchain()));
            for as_system in [false, true] {
                scripts.push(job(&Job {
                    os,
                    run_id: "r",
                    bucket: "b",
                    region: "x",
                    slot: 0,
                    program: Program::Cargo,
                    cargo_args: &cargo,
                    prepare: &[],
                    as_system,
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
            slot: 0,
            program: Program::Nextest,
            cargo_args: &args(cargo),
            prepare: &args(prepare),
            as_system: false,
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
        assert!(script.contains(" timeout -k 60 \"$(left)\" cargo-nextest \"${cargo_args[@]}\""));
        assert!(script.contains(" timeout -k 60 \"$(left)\" cargo \"${prepare_args[@]}\""));
        // A failed command before it ends the job with its status; nextest never runs then.
        let prepare = script.find("cargo \"${prepare_args[@]}\"").unwrap();
        let nextest = script.find("cargo-nextest \"${cargo_args[@]}\"").unwrap();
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
        assert!(body.contains("$code = Invoke-Logged 'cargo' $prepareArgs"));
        assert!(body.contains("if ($code -ne 0) { throw \"cargo exited with $code\" }"));
        assert!(body.contains("$log.WriteLine(\"== cargo-nextest $($cargoArgs -join ' ')\")"));
        assert!(body.contains("$code = Invoke-Logged 'cargo-nextest' $cargoArgs"));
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
