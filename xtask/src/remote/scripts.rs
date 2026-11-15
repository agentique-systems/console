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
//! run with those rights unless `--as-system` is given (meant for image and setup steps):
//!
//! - **Linux:** the image has a user `runner` without sudo rights; the job runs
//!   `sudo -u runner -H env … cargo …`.
//! - **Windows:** the image has a standard local user `console-runner` (member of `Users` only,
//!   granted "Log on as a batch job"). For each run the SYSTEM part of the job generates a
//!   random password on the instance, sets it on the account, registers the slot's scheduled
//!   task for that user with that password and run level `Limited` ("run whether the user is
//!   logged on or not"), and starts it: an ordinary Medium-integrity batch logon with the
//!   user's own profile. The password exists only in that process's memory and in Task
//!   Scheduler's credential store; it is never printed, logged, or sent anywhere. A
//!   machine-wide mutex keeps a concurrent run from changing it between another run's
//!   registration and its logon. (S4U tasks, which need no password, are refused with "Access
//!   is denied" when SYSTEM registers them for another user, with or without the batch right.)
//!   The SYSTEM part then follows the task's log file and uploads the results. With
//!   `--as-system` the same script runs as a child process instead. No WMI, no token
//!   manipulation: Task Scheduler is the standard way for a service to start a program as
//!   another user. A later work package can give the same user an auto-logon desktop session
//!   for GUI tests (it then sets a password of its own).
//!
//! Every job log starts with the identity it runs under (`id`, `whoami /user /groups`).
//! Compilations go through `sccache`, whose server runs the compiler: the user's runs and
//! `--as-system` runs use different server ports, so a SYSTEM server never compiles user code.

use anyhow::{Context as _, bail};

use super::{Os, pins};

/// A builder powers itself off after this long without a running command.
pub const IDLE_MINUTES: u32 = 20;

/// The default and largest lifetime of a builder.
pub const MAX_LIFETIME_MINUTES: u32 = 180;

/// The smallest lifetime `remote launch` accepts (for testing the self-destruct).
pub const MIN_LIFETIME_MINUTES: u32 = 10;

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

/// User data: arms the lifetime timer and installs the idle check. With the instance's
/// shutdown behaviour `terminate`, either one terminates the instance.
pub fn user_data(os: Os, lifetime_minutes: u32) -> String {
    let values = [
        ("LIFETIME_MIN", lifetime_minutes.to_string()),
        ("LIFETIME_SECS", (u64::from(lifetime_minutes) * 60).to_string()),
        ("IDLE_MIN", IDLE_MINUTES.to_string()),
        ("IDLE_SECS", (IDLE_MINUTES * 60).to_string()),
    ];
    fill(if os.is_windows() { WINDOWS_USER_DATA } else { LINUX_USER_DATA }, &values)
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
    /// Arguments of `cargo`, checked with [`check_args`].
    pub cargo_args: &'a [String],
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
            ("BUCKET", ps_quote(job.bucket)),
            ("WORK", ps_quote(&format!(r"C:\r\s{}", job.slot))),
            ("OUT", ps_quote(&format!(r"C:\r\out-{}", job.run_id))),
        ];
        let mut body_values = common.to_vec();
        body_values.extend([
            ("REGION", ps_quote(job.region)),
            ("CACHE_PREFIX", ps_quote(&cache_prefix)),
            ("SCCACHE_PORT", ps_quote(sccache_port)),
            ("CARGO_ARGS", ps_array(job.cargo_args)),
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
        let as_user = if job.as_system { "" } else { "sudo -u runner -H" };
        let values = [
            ("RUN", sh_quote(job.run_id)),
            ("BUCKET", sh_quote(job.bucket)),
            ("REGION", sh_quote(job.region)),
            ("CACHE_PREFIX", sh_quote(&cache_prefix)),
            ("SCCACHE_PORT", sccache_port.to_string()),
            ("WORK", sh_quote(&format!("/var/console/s{}", job.slot))),
            ("AS_USER", as_user.to_string()),
            ("CARGO_ARGS", quoted.join(" ")),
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
# Console builder self-destruct. The instance's shutdown behaviour is "terminate", so a power-off
# ends it: after @LIFETIME_MIN@ minutes at the latest, or after @IDLE_MIN@ minutes without a
# running command.
shutdown -h +@LIFETIME_MIN@ 'console builder: maximum lifetime reached'
mkdir -p /var/console/active
cat > /usr/local/sbin/console-idle <<'CONSOLE_IDLE_EOF'
#!/bin/bash
# Powers off after @IDLE_MIN@ minutes without a running command (a file in /var/console/active).
if [ -n "$(ls -A /var/console/active 2>/dev/null)" ]; then exit 0; fi
now=$(date +%s)
boot=$(( now - $(cut -d. -f1 /proc/uptime) ))
last=$(stat -c %Y /var/console/last-activity 2>/dev/null || echo 0)
if [ "$last" -lt "$boot" ]; then last=$boot; fi
if [ $(( now - last )) -ge @IDLE_SECS@ ]; then shutdown -h now 'console builder: idle'; fi
CONSOLE_IDLE_EOF
chmod 0755 /usr/local/sbin/console-idle
systemd-run --unit=console-idle --on-active=60 --on-unit-active=60 /usr/local/sbin/console-idle
"##;

const WINDOWS_USER_DATA: &str = r##"<powershell>
# Console builder self-destruct. The instance's shutdown behaviour is "terminate", so a shutdown
# ends it: after @LIFETIME_MIN@ minutes at the latest, or after @IDLE_MIN@ minutes without a
# running command.
& shutdown.exe /s /t @LIFETIME_SECS@ /c 'console builder: maximum lifetime reached'
New-Item -ItemType Directory -Force -Path 'C:\console\active' | Out-Null
$idle = @'
# Shuts down after @IDLE_MIN@ minutes without a running command (a file in C:\console\active).
$active = @(Get-ChildItem -Path 'C:\console\active' -File -ErrorAction SilentlyContinue)
if ($active.Count -gt 0) { exit 0 }
$last = (Get-Date).AddMilliseconds(-[double][Environment]::TickCount)
$marker = Get-Item -Path 'C:\console\last-activity' -ErrorAction SilentlyContinue
if ($marker -and $marker.LastWriteTime -gt $last) { $last = $marker.LastWriteTime }
if (((Get-Date) - $last).TotalSeconds -ge @IDLE_SECS@) {
  & shutdown.exe /a
  & shutdown.exe /s /t 0 /c 'console builder: idle'
}
'@
Set-Content -Path 'C:\console\idle.ps1' -Value $idle -Encoding ASCII
$action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument '-NonInteractive -File C:\console\idle.ps1'
$trigger = New-ScheduledTaskTrigger -Once -At (Get-Date).AddMinutes(1) -RepetitionInterval (New-TimeSpan -Minutes 1) -RepetitionDuration (New-TimeSpan -Hours 4)
Register-ScheduledTask -TaskName 'console-idle' -Action $action -Trigger $trigger -User 'SYSTEM' -RunLevel Highest -Force | Out-Null
</powershell>
"##;

const LINUX_JOB: &str = r##"set -uo pipefail
# One output stream: SSM logs stdout and stderr separately, which would reorder lines.
exec 2>&1
export HOME=/root
export PATH=/opt/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
run=@RUN@
bucket=@BUCKET@
work=@WORK@
out="/var/console/out-$run"
# The user's command runs as `runner` (no sudo rights) unless --as-system: an empty prefix.
as_user=(@AS_USER@)
build_env=(env RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH="$PATH"
  CARGO_TERM_COLOR=never CARGO_INCREMENTAL=0 RUSTC_WRAPPER=sccache
  SCCACHE_BUCKET=@BUCKET@ SCCACHE_REGION=@REGION@ SCCACHE_S3_KEY_PREFIX=@CACHE_PREFIX@
  SCCACHE_S3_USE_SSL=true SCCACHE_SERVER_PORT=@SCCACHE_PORT@)
code=1
mkdir -p /var/console/active "$out"
touch "/var/console/active/$run" /var/console/last-activity
finish() {
  echo "$code" > "$out/exit-code"
  "${as_user[@]}" "${build_env[@]}" sccache --show-stats > "$out/sccache.txt" 2>&1
  if [ -d "$work/target/nextest" ]; then
    (cd "$work/target" && find nextest -name junit.xml -exec cp --parents {} "$out/" \;)
  fi
  if [ -d "$work/target/criterion" ]; then
    (cd "$work/target" && find criterion -name '*.json' -exec cp --parents {} "$out/" \;)
  fi
  aws s3 cp "$out" "s3://$bucket/results/$run/" --recursive --only-show-errors \
    || echo "warning: uploading the results failed"
  cd /
  rm -rf "$out" "$work" "/var/console/active/$run"
  touch /var/console/last-activity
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
echo "== cargo @CARGO_ARGS@"
started=$(date +%s)
"${as_user[@]}" "${build_env[@]}" cargo @CARGO_ARGS@ 2>&1 | tee "$out/cargo.log"
code=${PIPESTATUS[0]}
echo "== cargo exited with $code after $(( $(date +%s) - started )) s"
exit "$code"
"##;

/// The SYSTEM part of a Windows job: markers, a clean slot, the user's scheduled task (or a
/// child process with `--as-system`), the log stream, the results, and the cleanup.
const WINDOWS_JOB: &str = r##"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false } catch { }
$env:Path = 'C:\Program Files\Amazon\AWSCLIV2;' + $env:Path
$run = @RUN@
$bucket = @BUCKET@
$work = @WORK@
$out = @OUT@
$slot = @SLOT@
$asSystem = @AS_SYSTEM@
$timeoutMinutes = @TIMEOUT_MIN@
$taskScript = "C:\r\task-$slot.ps1"
$taskName = "console-run-$slot"
$log = Join-Path $out 'job.log'
$body = @'
@BODY@
'@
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
$position = 0
function Show-Log([bool]$All) {
  if (-not (Test-Path $log)) { return }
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
New-Item -ItemType Directory -Force -Path 'C:\console\active' | Out-Null
New-Item -ItemType File -Force -Path "C:\console\active\$run" | Out-Null
Set-Content -Path 'C:\console\last-activity' -Value $run
$code = 1
try {
  foreach ($dir in @($work, $out)) { if (Test-Path $dir) { Remove-Item -Recurse -Force -Path $dir } }
  New-Item -ItemType Directory -Force -Path $out | Out-Null
  Set-Content -Path $taskScript -Value $body -Encoding UTF8
  if ($asSystem) {
    Write-Output '== running as SYSTEM (--as-system)'
    $process = Start-Process -FilePath 'powershell.exe' -ArgumentList @('-NonInteractive', '-File', $taskScript) -WindowStyle Hidden -PassThru
    $null = $process.Handle
    $running = { -not $process.HasExited }
  } else {
    Write-Output '== running as console-runner (standard user, scheduled task, run level Limited)'
    $action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument "-NonInteractive -File $taskScript"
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
      while (-not (& $running) -and -not (Test-Path "$out\exit-code") -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 500 }
    } finally {
      $mutex.ReleaseMutex()
      $mutex.Dispose()
    }
  }
  $started = Get-Date
  while ($true) {
    $finished = (Test-Path "$out\exit-code") -and -not (& $running)
    Show-Log $false
    if ($finished) { break }
    if (-not (& $running) -and ((Get-Date) - $started).TotalSeconds -gt 60) {
      Show-Log $true
      if (-not (Test-Path "$out\exit-code")) {
        if ($asSystem) { $result = $process.ExitCode } else { $result = (Get-ScheduledTaskInfo -TaskName $taskName).LastTaskResult }
        Write-Output ("error: the job stopped without an exit code (result 0x{0:X8})" -f $result)
        break
      }
    }
    Start-Sleep -Seconds 2
  }
  Show-Log $true
  if (Test-Path "$out\exit-code") { $code = [int]((Get-Content -Path "$out\exit-code" -Raw).Trim()) }
} catch {
  Write-Output "error: $_"
} finally {
  $ErrorActionPreference = 'Continue'
  Copy-Results 'nextest' 'junit.xml'
  Copy-Results 'criterion' '*.json'
  & aws s3 cp $out "s3://$bucket/results/$run/" --recursive --only-show-errors 2>&1 | ForEach-Object { "$_" }
  if ($LASTEXITCODE -ne 0) { Write-Output 'warning: uploading the results failed' }
  Remove-Item -Recurse -Force -Path $out, $work, $taskScript, "C:\console\active\$run" -ErrorAction SilentlyContinue
  Set-Content -Path 'C:\console\last-activity' -Value $run
}
exit $code
"##;

/// The part of a Windows job that runs as `console-runner` (or as SYSTEM with `--as-system`):
/// identity, fetch, clone, cargo. It writes everything to `job.log` and its status to
/// `exit-code`, last, which tells the SYSTEM part that it is done.
const WINDOWS_JOB_BODY: &str = r##"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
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
  & $File @Arguments 2>&1 | ForEach-Object { $log.WriteLine("$_") }
  $LASTEXITCODE
}
function Invoke-Step([string]$File, [string[]]$Arguments) {
  $status = Invoke-Logged $File $Arguments
  if ($status -ne 0) { throw "$File exited with $status" }
}
$code = 1
try {
  $log.WriteLine('== identity')
  Invoke-Step 'whoami.exe' @('/user', '/groups')
  $log.WriteLine("profile: $env:USERPROFILE")
  $log.WriteLine("== fetch $run")
  Invoke-Step 'aws' @('s3', 'cp', "s3://$bucket/bundles/$run.bundle", "$out\src.bundle", '--only-show-errors')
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
  $cargoArgs = @CARGO_ARGS@
  $log.WriteLine("== cargo $($cargoArgs -join ' ')")
  $started = Get-Date
  $code = Invoke-Logged 'cargo' $cargoArgs
  $log.WriteLine(("== cargo exited with {0} after {1:N0} s" -f $code, ((Get-Date) - $started).TotalSeconds))
} catch {
  $log.WriteLine("error: $_")
} finally {
  $ErrorActionPreference = 'Continue'
  Set-Location -Path 'C:\'
  & sccache --show-stats 2>&1 | ForEach-Object { "$_" } | Set-Content -Path "$out\sccache.txt" -Encoding ASCII
  $log.Close()
  Set-Content -Path "$out\exit-code" -Value $code -Encoding ASCII
}
exit $code
"##;

const LINUX_BAKE: &str = r##"set -euo pipefail
# One output stream: SSM logs stdout and stderr separately, which would reorder lines.
exec 2>&1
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
echo "== user runner (no sudo rights); owns the toolchain so that its builds can use it"
id runner > /dev/null 2>&1 || useradd --create-home --shell /bin/bash runner
chown -R runner:runner /opt/rustup /opt/cargo
id runner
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
$dl = 'C:\console\dl'
New-Item -ItemType Directory -Force -Path 'C:\console\active', $dl, 'C:\rust\cargo\bin' | Out-Null
New-Item -ItemType File -Force -Path 'C:\console\active\bake' | Out-Null
Set-Content -Path 'C:\console\last-activity' -Value 'bake'
function Invoke-Native([string]$File, [string[]]$Arguments) {
  $ErrorActionPreference = 'Continue'
  $global:LASTEXITCODE = 1
  & $File @Arguments 2>&1 | ForEach-Object { "$_" }
  if ($LASTEXITCODE -ne 0) { throw "$File exited with $LASTEXITCODE" }
}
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
  Invoke-Native 'tar.exe' @('-xzf', $Archive, '-C', $dir)
  $file = Get-ChildItem -Path $dir -Recurse -File -Filter $Exe | Select-Object -First 1
  if (-not $file) { throw "$Exe not found in $Archive" }
  Copy-Item -Path $file.FullName -Destination "C:\rust\cargo\bin\$Exe" -Force
}
Write-Output '== AWS CLI @AWS_VERSION@'
Get-Pinned '@AWS_URL@' '@AWS_SHA@' "$dl\awscli.msi"
Install-Package 'msiexec.exe' @('/i', "$dl\awscli.msi", '/qn', '/norestart')
Write-Output '== Git for Windows @GIT_VERSION@'
Get-Pinned '@GIT_URL@' '@GIT_SHA@' "$dl\git.exe"
Install-Package "$dl\git.exe" @('/VERYSILENT', '/NORESTART', '/NOCANCEL', '/SP-', '/SUPPRESSMSGBOXES')
Write-Output '== PowerShell @PWSH_VERSION@'
Get-Pinned '@PWSH_URL@' '@PWSH_SHA@' "$dl\pwsh.msi"
Install-Package 'msiexec.exe' @('/i', "$dl\pwsh.msi", '/qn', '/norestart', 'ADD_PATH=1')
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
[Environment]::SetEnvironmentVariable('RUSTUP_HOME', 'C:\rust\rustup', 'Machine')
[Environment]::SetEnvironmentVariable('CARGO_HOME', 'C:\rust\cargo', 'Machine')
$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')
if (($machinePath -split ';') -notcontains 'C:\rust\cargo\bin') {
  [Environment]::SetEnvironmentVariable('Path', "C:\rust\cargo\bin;$machinePath", 'Machine')
}
Write-Output '== versions'
$env:Path = 'C:\rust\cargo\bin;C:\Program Files\Git\cmd;C:\Program Files\Amazon\AWSCLIV2;C:\Program Files\PowerShell\7;' + $env:Path
Invoke-Native 'rustc' @('--version')
Invoke-Native 'cargo' @('--version')
Invoke-Native 'cargo' @('nextest', '--version')
Invoke-Native 'cargo' @('deny', '--version')
Invoke-Native 'sccache' @('--version')
Invoke-Native 'aws' @('--version')
Invoke-Native 'git' @('--version')
Invoke-Native 'pwsh' @('--version')
Invoke-Native 'C:\Program Files\Git\bin\bash.exe' @('--version')
Invoke-Native "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" @('-products', '*', '-property', 'installationVersion')
Invoke-Native 'rustup' @('target', 'list', '--installed')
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
New-Item -ItemType Directory -Force -Path 'C:\r' | Out-Null
Invoke-Native 'icacls.exe' @('C:\r', '/grant', 'console-runner:(OI)(CI)M')
Invoke-Native 'icacls.exe' @('C:\rust', '/grant', 'console-runner:(OI)(CI)M')
Write-Output '== console-runner: Log on as a batch job (needed by tasks that run whether or not the user is logged on)'
$sid = (Get-LocalUser -Name 'console-runner').SID.Value
# secedit lists a local account by name or as *SID, depending on whether it resolves the SID.
function Test-BatchRight([string]$Line) { $Line.Contains("*$sid") -or ($Line -match '[= ,]console-runner(,|$)') }
Invoke-Native 'secedit.exe' @('/export', '/cfg', 'C:\console\rights.inf', '/areas', 'USER_RIGHTS') | Out-Null
$rights = @(Get-Content -Path 'C:\console\rights.inf')
if (-not (Test-BatchRight "$($rights -match '^SeBatchLogonRight ')")) {
  if ($rights -match '^SeBatchLogonRight ') {
    $rights = $rights -replace '^(SeBatchLogonRight .*)$', "`$1,*$sid"
  } else {
    $rights = $rights -replace '^\[Privilege Rights\]$', "[Privilege Rights]`r`nSeBatchLogonRight = *$sid"
  }
  Set-Content -Path 'C:\console\rights.inf' -Value $rights -Encoding Unicode
  Invoke-Native 'secedit.exe' @('/configure', '/db', 'C:\console\rights.sdb', '/cfg', 'C:\console\rights.inf', '/areas', 'USER_RIGHTS') | Out-Null
  Invoke-Native 'secedit.exe' @('/export', '/cfg', 'C:\console\rights.inf', '/areas', 'USER_RIGHTS') | Out-Null
}
$line = "$(@(Get-Content -Path 'C:\console\rights.inf') -match '^SeBatchLogonRight ')"
Write-Output $line
if (-not (Test-BatchRight $line)) { throw 'console-runner did not get the batch logon right' }
Remove-Item -Force -Path 'C:\console\rights.inf', 'C:\console\rights.sdb' -ErrorAction SilentlyContinue
Write-Output '== console-runner check (password task, run level Limited: what every run does)'
Set-Content -Path 'C:\r\check.ps1' -Encoding ASCII -Value 'whoami.exe /user /groups | Out-File -FilePath C:\r\check.txt -Encoding ascii; "profile: $env:USERPROFILE" | Out-File -FilePath C:\r\check.txt -Append -Encoding ascii'
$action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument '-NonInteractive -File C:\r\check.ps1'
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
while (-not (Test-Path 'C:\r\check.txt') -or (Get-ScheduledTask -TaskName 'console-run-check').State -eq 'Running') {
  if ((Get-Date) -gt $deadline) {
    throw ('the console-runner check did not finish; task result 0x{0:X8}' -f (Get-ScheduledTaskInfo -TaskName 'console-run-check').LastTaskResult)
  }
  Start-Sleep -Seconds 2
}
Get-Content -Path 'C:\r\check.txt'
if (-not (Select-String -Path 'C:\r\check.txt' -Pattern 'Medium Mandatory Level' -SimpleMatch -Quiet)) { throw 'console-runner does not run at Medium integrity' }
if (Select-String -Path 'C:\r\check.txt' -Pattern 'BUILTIN\Administrators' -SimpleMatch -Quiet) { throw 'console-runner has administrator rights' }
Unregister-ScheduledTask -TaskName 'console-run-check' -Confirm:$false
Remove-Item -Force -Path 'C:\r\check.ps1', 'C:\r\check.txt'
Write-Output '== EC2Launch reset (user data runs again on instances launched from the image)'
Invoke-Native "$env:ProgramFiles\Amazon\EC2Launch\EC2Launch.exe" @('reset', '-c')
Remove-Item -Recurse -Force -Path $dl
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
    fn user_data_arms_both_timers() {
        let linux = user_data(Os::LinuxArm64, 10);
        assert!(linux.starts_with("#!/bin/bash\n"));
        assert!(linux.contains("shutdown -h +10 "));
        assert!(linux.contains("-ge 1200 ]"));
        assert!(linux.contains("systemd-run --unit=console-idle"));
        no_placeholder_left(&linux);

        let windows = user_data(Os::Windows, 180);
        assert!(windows.starts_with("<powershell>\n") && windows.ends_with("</powershell>\n"));
        assert!(windows.contains("shutdown.exe /s /t 10800 "));
        assert!(windows.contains("-ge 1200)"));
        assert!(windows.contains("Register-ScheduledTask -TaskName 'console-idle'"));
        no_placeholder_left(&windows);
    }

    fn linux_job(as_system: bool) -> String {
        let cargo = args(&["nextest", "run", "-E", "test(it's)"]);
        job(&Job {
            os: Os::LinuxArm64,
            run_id: "20261115-190405-ab12",
            bucket: "console-build-1-eu-north-1",
            region: "eu-north-1",
            slot: 0,
            cargo_args: &cargo,
            as_system,
            timeout_minutes: 60,
        })
    }

    fn windows_job(as_system: bool, cargo: &[&str]) -> String {
        let cargo = args(cargo);
        job(&Job {
            os: Os::Windows,
            run_id: "r1",
            bucket: "b",
            region: "eu-north-1",
            slot: 1,
            cargo_args: &cargo,
            as_system,
            timeout_minutes: 45,
        })
    }

    #[test]
    fn fill_substitutes_once_and_never_rescans_values() {
        let text = fill("a @X@ b @Y@ @Z@ c@d @(e)", &[("X", "@Y@".into()), ("Y", "y".into())]);
        assert_eq!(text, "a @Y@ b y @Z@ c@d @(e)");
    }

    #[test]
    fn the_linux_job_runs_quoted_cargo_arguments_as_runner_in_its_slot() {
        let script = linux_job(false);
        no_placeholder_left(&script);
        assert!(script.starts_with("mkdir -p /var/console\ncat > /var/console/job-20261115"));
        assert!(script.ends_with("exec bash /var/console/job-20261115-190405-ab12.sh\n"));
        assert_eq!(script.matches("\nCONSOLE_SCRIPT_EOF\n").count(), 1);
        assert!(script.contains("\nas_user=(sudo -u runner -H)\n"));
        assert!(script.contains(
            "\n\"${as_user[@]}\" \"${build_env[@]}\" cargo 'nextest' 'run' '-E' 'test(it'\\''s)' 2>&1 | tee"
        ));
        assert!(script.contains("\n\"${as_user[@]}\" id\n"));
        assert!(script.contains("chown -R runner:runner \"$work\""));
        assert!(script.contains("work='/var/console/s0'"));
        assert!(script.contains("SCCACHE_S3_KEY_PREFIX='cache/linux-arm64/'"));
        assert!(script.contains("SCCACHE_SERVER_PORT=4226"));
        assert!(script.contains("results/$run/"));
        assert!(script.contains("trap finish EXIT"));
    }

    #[test]
    fn the_linux_job_runs_as_root_only_with_as_system() {
        let script = linux_job(true);
        assert!(script.contains("\nas_user=()\n"));
        assert!(script.contains("SCCACHE_SERVER_PORT=4227"));
    }

    #[test]
    fn the_windows_job_starts_a_limited_s4u_task_for_the_standard_user() {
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
        assert!(script.contains("Invoke-Step 'whoami.exe' @('/user', '/groups')"));
        assert!(script.trim_end().ends_with("exit $code"));
        // The body travels inside a single-quoted here-string: no line of it may end the string.
        let body = script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap();
        assert!(body.contains("$ErrorActionPreference = 'Stop'"));
        assert!(!body.lines().any(|line| line.starts_with("'@")));
    }

    #[test]
    fn the_windows_job_runs_as_system_only_with_as_system() {
        let script = windows_job(true, &["check"]);
        assert!(script.contains("$asSystem = $true\n"));
        assert!(script.contains("$env:SCCACHE_SERVER_PORT = '4227'"));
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
            scripts.push(user_data(os, 30));
            scripts.push(bake(os, &toolchain()));
            for as_system in [false, true] {
                scripts.push(job(&Job {
                    os,
                    run_id: "r",
                    bucket: "b",
                    region: "x",
                    slot: 0,
                    cargo_args: &cargo,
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
}
