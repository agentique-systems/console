//! The fresh-machine check's scripts (spec §17 M0 exit: "a fresh Windows machine with the
//! documented prerequisites can clone, build, test, and run a dev instance"; see "Fresh
//! machine" in `docs/infra/remote.md`).
//!
//! A fresh machine boots from the base image, not a builder image: it has the SSM agent, the
//! guard, the standard user `console-runner` logged on to the desktop, the AWS CLI (the farm's
//! own tool, to fetch the bundle and upload results), and nothing the README lists. The steps
//! are the README's commands, in the README's order, as scripts in `scripts/fresh/`. They run
//! as jobs of the ordinary Windows job (the SYSTEM part is unchanged; only the part that runs
//! the work is different): the administrator-level installs as SYSTEM, the rest as
//! `console-runner` in its desktop session.
//!
//! One rule keeps the farm's boundary intact: every SYSTEM step runs before the first step of
//! the user. SYSTEM then never executes anything of a machine on which the user has run code.
//!
//! **Linux** (`--os linux-arm64`, M3-05: F-047 on Ubuntu 24.04): the machine boots from
//! Canonical's Ubuntu Server 24.04 image with the builder guard only. The farm's preparation
//! (root) adds the AWS CLI, the standard user `runner` (no sudo rights), and what the `dev`
//! step's screen needs (an X server in memory, Mesa's software Vulkan, `xwininfo`, ImageMagick;
//! the step runs with a runtime directory and a D-Bus session, as at a desktop login): none of it
//! is a README prerequisite. Then the README's Linux steps run from
//! `scripts/fresh/linux/` ([`LINUX_STEPS`]): the `apt-get` installs as root (the README's
//! `sudo`), everything after them as `runner`, each step in a new login shell (as after "open a
//! new terminal") with `set -eo pipefail` first. Root runs every root step before the first
//! step of the user here too, and uploads only its own log; `runner` uploads its own
//! screenshots ([`linux_job`]).

use super::*;

/// Who runs a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    /// SYSTEM stands in for the administrator of the README's system-level installs.
    System,
    /// `console-runner`, in its desktop session (a standard user with a desktop).
    User,
}

/// Where a step's script comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The farm's own preparation, not a README step (see [`FARM_PREP`]).
    Farm,
    /// A file of `scripts/fresh/` in the checked-out `HEAD`.
    File(&'static str),
}

/// One step of the check.
#[derive(Clone, Copy, Debug)]
pub struct Step {
    /// Name, as the log and the report show it.
    pub name: &'static str,
    /// Who runs it.
    pub who: Who,
    /// Its script.
    pub origin: Origin,
    /// Expected time in minutes (a job's timeout is the sum, at most [`MAX_TIMEOUT_MINUTES`]).
    pub minutes: u32,
    /// Fetch the bundle of `HEAD` first and name it in `CONSOLE_BUNDLE` (it stands in for the
    /// GitHub repository).
    pub bundle: bool,
    /// Save screenshots of the desktop while the step runs.
    pub screenshots: bool,
}

const fn step(name: &'static str, who: Who, origin: Origin, minutes: u32) -> Step {
    Step { name, who, origin, minutes, bundle: false, screenshots: false }
}

/// The steps, in order: the README's "Prerequisites", "Clone, bootstrap, build, test", and "Run
/// a development instance", then the M0-19 follow-up.
pub const STEPS: [Step; 12] = [
    step("farm", Who::System, Origin::Farm, 10),
    step("git", Who::System, Origin::File("01-git.ps1"), 10),
    step("build-tools", Who::System, Origin::File("02-build-tools.ps1"), 40),
    step("rustup", Who::User, Origin::File("03-rustup.ps1"), 10),
    Step { bundle: true, ..step("clone", Who::User, Origin::File("04-clone.ps1"), 5) },
    step("bootstrap", Who::User, Origin::File("05-bootstrap.ps1"), 30),
    step("conpty", Who::User, Origin::File("06-conpty.ps1"), 5),
    step("vt", Who::User, Origin::File("07-vt.ps1"), 20),
    step("build", Who::User, Origin::File("08-build.ps1"), 60),
    step("ci", Who::User, Origin::File("09-ci.ps1"), 60),
    Step { screenshots: true, ..step("dev", Who::User, Origin::File("10-dev.ps1"), 10) },
    step("procenv", Who::User, Origin::File("11-procenv.ps1"), 20),
];

/// The Linux steps, in order: the farm's preparation, then the README's Linux "Prerequisites"
/// (`apt-get`, then rustup), "Clone, bootstrap, build, test", and "Run a development instance".
/// [`Who::System`] is root here.
pub const LINUX_STEPS: [Step; 9] = [
    step("farm", Who::System, Origin::Farm, 10),
    step("packages", Who::System, Origin::File("linux/01-packages.sh"), 15),
    step("rustup", Who::User, Origin::File("linux/02-rustup.sh"), 5),
    Step { bundle: true, ..step("clone", Who::User, Origin::File("linux/03-clone.sh"), 5) },
    step("bootstrap", Who::User, Origin::File("linux/04-bootstrap.sh"), 30),
    step("vt", Who::User, Origin::File("linux/05-vt.sh"), 20),
    step("build", Who::User, Origin::File("linux/06-build.sh"), 40),
    step("ci", Who::User, Origin::File("linux/07-ci.sh"), 60),
    Step { screenshots: true, ..step("dev", Who::User, Origin::File("linux/08-dev.sh"), 10) },
];

/// The steps of the check on `os`.
pub fn steps_of(os: Os) -> &'static [Step] {
    if os.is_windows() { &STEPS } else { &LINUX_STEPS }
}

/// The steps of `os` from `from` to `until` (names; both inclusive; default: first and last).
pub fn select(os: Os, from: Option<&str>, until: Option<&str>) -> Result<Vec<Step>, String> {
    let steps = steps_of(os);
    let find = |name: &str| {
        steps.iter().position(|s| s.name == name).ok_or_else(|| {
            let names: Vec<&str> = steps.iter().map(|s| s.name).collect();
            format!("no step {name:?}; the steps are {}", names.join(", "))
        })
    };
    let first = from.map(find).transpose()?.unwrap_or(0);
    let last = until.map(find).transpose()?.unwrap_or(steps.len() - 1);
    if first > last {
        return Err("--from comes after --until".into());
    }
    Ok(steps[first..=last].to_vec())
}

/// The name of the first step of the user on `os`.
pub fn first_user_step(os: Os) -> &'static str {
    steps_of(os).iter().find(|s| s.who == Who::User).map_or("", |s| s.name)
}

/// Groups consecutive steps of one kind into jobs. Fails when a SYSTEM step comes after a step
/// of the user: SYSTEM must never run on a machine where the user has already run code.
pub fn phases(steps: &[Step]) -> Result<Vec<Vec<Step>>, String> {
    let mut jobs: Vec<Vec<Step>> = Vec::new();
    for step in steps {
        match jobs.last_mut() {
            Some(job) if job[0].who == step.who => job.push(*step),
            Some(_) if step.who == Who::System => {
                return Err(format!(
                    "step {:?} runs as SYSTEM after a step of the user; every SYSTEM step must \
                     come first",
                    step.name
                ));
            }
            _ => jobs.push(vec![*step]),
        }
    }
    Ok(jobs)
}

impl Step {
    /// The path of the step's script in the repository (`None` for the farm's preparation).
    pub fn repo_path(&self) -> Option<String> {
        match self.origin {
            Origin::Farm => None,
            Origin::File(file) => Some(format!("scripts/fresh/{file}")),
        }
    }

    /// The script that runs on `os`: the farm preparation, or `text` (the file's content) with
    /// the pinned downloads filled in. Fails when a placeholder is left or `text` is missing.
    pub fn script(&self, os: Os, text: Option<&str>) -> Result<String, String> {
        if !os.is_windows() {
            let pins = pins::for_os(os);
            let (aws, rustup) = (pins.aws_cli, pins.rustup_init);
            let values = [
                ("AWS_VERSION", aws.version.to_string()),
                ("AWS_URL", aws.url.to_string()),
                ("AWS_SHA", aws.sha256.to_string()),
                ("RUSTUP_VERSION", rustup.version.to_string()),
                ("RUSTUP_URL", rustup.url.to_string()),
                ("RUSTUP_SHA", rustup.sha256.to_string()),
                ("ROOT_PATH", LINUX_ROOT_PATH.to_string()),
            ];
            let template = match self.origin {
                Origin::Farm => LINUX_FARM_PREP,
                Origin::File(file) => {
                    text.ok_or_else(|| format!("scripts/fresh/{file} is missing"))?
                }
            };
            let script = fill(template, &values);
            return match left_placeholder(&script) {
                Some(name) => Err(format!("{}: placeholder @{name}@ is not filled", self.name)),
                None => Ok(script),
            };
        }
        let pins = pins::for_os(Os::Windows);
        let windows = pins.windows.ok_or("no Windows pins")?;
        let (git, vs) = (windows.git, windows.vs);
        let values = [
            ("GIT_VERSION", git.version.to_string()),
            ("GIT_URL", git.url.to_string()),
            ("GIT_SHA", git.sha256.to_string()),
            ("VS_VERSION", vs.version.to_string()),
            ("VS_URL", vs.url.to_string()),
            ("VS_SHA", vs.sha256.to_string()),
            ("RUSTUP_VERSION", pins.rustup_init.version.to_string()),
            ("RUSTUP_URL", pins.rustup_init.url.to_string()),
            ("RUSTUP_SHA", pins.rustup_init.sha256.to_string()),
            ("AWS_VERSION", pins.aws_cli.version.to_string()),
            ("AWS_URL", pins.aws_cli.url.to_string()),
            ("AWS_SHA", pins.aws_cli.sha256.to_string()),
        ];
        let template = match self.origin {
            Origin::Farm => FARM_PREP,
            Origin::File(file) => text.ok_or_else(|| format!("scripts/fresh/{file} is missing"))?,
        };
        let script = fill(template, &values);
        match left_placeholder(&script) {
            Some(name) => Err(format!("{}: placeholder @{name}@ is not filled", self.name)),
            None => Ok(script),
        }
    }
}

/// One job: consecutive steps of one kind, with their scripts.
pub struct FreshJob<'a> {
    /// ID of the job (names its results and its directories on the machine).
    pub run_id: &'a str,
    /// Project bucket.
    pub bucket: &'a str,
    /// Region of the bucket.
    pub region: &'a str,
    /// Object key of the bundle of `HEAD` (`bundles/<check>.bundle`).
    pub bundle: &'a str,
    /// The steps and their scripts (from [`Step::script`]); all of one kind.
    pub steps: &'a [(Step, String)],
}

impl FreshJob<'_> {
    /// The job's timeout in minutes: the steps' expected times, within SSM's limits.
    pub fn timeout_minutes(&self) -> u32 {
        let sum: u32 = self.steps.iter().map(|(s, _)| s.minutes).sum();
        sum.clamp(5, MAX_TIMEOUT_MINUTES)
    }

    /// Who runs the job.
    pub fn who(&self) -> Who {
        self.steps.first().map_or(Who::User, |(s, _)| s.who)
    }
}

/// The job script: the ordinary Windows job (see [`super::job`]) whose work part runs the
/// steps one after the other and records each one's time, disk use, and download volume.
pub fn job(job: &FreshJob<'_>) -> String {
    let system = job.who() == Who::System;
    let common = [
        ("RUN", ps_quote(job.run_id)),
        ("RUN_DIR", ps_quote(&format!(r"{WINDOWS_RUNS}\{}", job.run_id))),
        ("RUN_FILES", ps_quote(&format!(r"{WINDOWS_RUN_FILES}\{}", job.run_id))),
        ("DESKTOP", ps_bool(!system)),
    ];
    let rows: Vec<Vec<String>> = job
        .steps
        .iter()
        .map(|(step, script)| {
            vec![
                step.name.to_string(),
                script.clone(),
                u8::from(step.bundle).to_string(),
                u8::from(step.screenshots).to_string(),
            ]
        })
        .collect();
    let mut body_values = common.to_vec();
    body_values.extend([
        ("BUCKET", ps_quote(job.bucket)),
        ("BUNDLE", ps_quote(job.bundle)),
        ("REGION", ps_quote(job.region)),
        ("SHOT_EVERY", SCREENSHOT_EVERY_SECS.to_string()),
        ("SHOT_MAX", SCREENSHOT_MAX.to_string()),
        ("STEPS", ps_array_of_arrays(&rows)),
        ("AS_USER", ps_bool(!system)),
        ("SCREEN_LOOP", PS_SCREEN_LOOP.to_string()),
        ("FINISH_RUN", PS_FINISH_RUN.to_string()),
    ]);
    let mut values = common.to_vec();
    values.extend([
        // A fresh machine has no scratch volume.
        ("SCRATCH_VOLUME", String::new()),
        ("AS_SYSTEM", ps_bool(system)),
        ("KEEP", ps_quote("")),
        ("TIMEOUT_MIN", job.timeout_minutes().to_string()),
        ("MIN_FREE_GIB", MIN_FREE_GIB.to_string()),
        ("BUILDER_FULL", BUILDER_FULL.to_string()),
        ("BUILDER_LOST", BUILDER_LOST.to_string()),
        ("STOP_RUNNER", PS_STOP_RUNNER.to_string()),
        ("RUN_FILE", PS_RUN_FILE.to_string()),
        ("DESKTOP_SESSION", PS_DESKTOP_SESSION.to_string()),
        ("NEW_PASSWORD", PS_NEW_PASSWORD.to_string()),
        ("BODY", fill(FRESH_BODY, &body_values)),
    ]);
    fill(WINDOWS_JOB, &values)
}

/// The job script on Linux (root, through SSM): runs the steps one after the other, root's as
/// root and the user's as `runner` in a new login shell each, records each one's time, disk
/// use, and download volume, and stops at the first failing step. For the `dev` step it starts
/// an X server in memory as `runner` (display `:99`, Mesa's software Vulkan) and a screenshot
/// loop, whose pictures `runner` uploads itself. Root uploads its own log and the exit code.
pub fn linux_job(job: &FreshJob<'_>) -> String {
    let steps: String = job
        .steps
        .iter()
        .map(|(step, script)| {
            format!(
                "run_step {} {} {} {} {}\n",
                sh_quote(step.name),
                if step.who == Who::System { "root" } else { "user" },
                u8::from(step.bundle),
                u8::from(step.screenshots),
                sh_quote(&format!("set -eo pipefail\n{script}")),
            )
        })
        .collect();
    let values = [
        ("ROOT_PATH", LINUX_ROOT_PATH.to_string()),
        ("RUN", sh_quote(job.run_id)),
        ("BUCKET", sh_quote(job.bucket)),
        ("REGION", sh_quote(job.region)),
        ("BUNDLE", sh_quote(job.bundle)),
        ("TIMEOUT_MIN", job.timeout_minutes().to_string()),
        ("DISPLAY", LINUX_X_DISPLAY.to_string()),
        ("SCREEN", format!("{}x{}x24", LINUX_SCREEN.0, LINUX_SCREEN.1)),
        ("SHOT_EVERY", SCREENSHOT_EVERY_SECS.to_string()),
        ("SHOT_MAX", SCREENSHOT_MAX.to_string()),
        ("STEPS", steps),
    ];
    // SSM's shell is /bin/sh: the job goes into a file that bash runs, as every Linux job.
    wrap_bash(&format!("fresh-{}", job.run_id), &fill(LINUX_FRESH_JOB, &values))
}

/// The Linux farm preparation (root, first): the AWS CLI, pinned by version and SHA-256 (the
/// job fetches the bundle and uploads results with it), the standard user `runner`, and what the
/// `dev` step's screen needs. None of it is a README prerequisite.
const LINUX_FARM_PREP: &str = r##"export PATH=@ROOT_PATH@
export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y unzip xvfb x11-utils imagemagick mesa-vulkan-drivers
echo 'AWS CLI @AWS_VERSION@ (the farm fetches the bundle and uploads results with it)'
dl=/var/console/dl
mkdir -p "$dl"
curl -fsSL --retry 3 -o "$dl/awscli.zip" '@AWS_URL@'
echo '@AWS_SHA@  '"$dl/awscli.zip" | sha256sum -c -
rm -rf "$dl/awscli"
unzip -q "$dl/awscli.zip" -d "$dl/awscli"
"$dl/awscli/aws/install" --update
id runner >/dev/null 2>&1 || useradd -m -s /bin/bash runner
"##;

/// The Linux job (see [`linux_job`]).
const LINUX_FRESH_JOB: &str = r##"set -uo pipefail
export PATH=@ROOT_PATH@
run=@RUN@
bucket=@BUCKET@
region=@REGION@
bundle=@BUNDLE@
dir=/var/console/fresh/$run
mkdir -p /var/console/active "$dir"
chmod 0755 /var/console /var/console/fresh "$dir"
touch "/var/console/active/$run"
log=$dir/job.log
code=1
xserver=
shots=
user_path=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
say() { echo "$*" | tee -a "$log"; }
disk_used() { df --output=used -B1 / | tail -1 | tr -d ' '; }
received() { awk 'NR > 2 { sum += $2 } END { print sum + 0 }' /proc/net/dev; }
# One step: name, who (root or user), fetch the bundle (1), screenshots (1), script.
run_step() {
  local name=$1 who=$2 wants_bundle=$3 wants_screen=$4 text=$5 script started runtime=
  local -a extra=() session=()
  # After a failing step nothing more runs.
  [ "$code" = 0 ] || return 0
  say "== step $name"
  script=$dir/$name.sh
  printf '%s\n' "$text" > "$script"
  chmod 0644 "$script"
  if [ "$wants_bundle" = 1 ]; then
    aws s3 cp --region "$region" "s3://$bucket/$bundle" "$dir/console.bundle" --only-show-errors \
      || { say "fetching the bundle failed"; code=1; return; }
    chmod 0644 "$dir/console.bundle"
    extra+=("CONSOLE_BUNDLE=$dir/console.bundle")
  fi
  if [ "$wants_screen" = 1 ] && [ "$who" = user ]; then
    shots=$dir/screenshots-$name
    mkdir -p "$shots"
    chown runner "$shots"
    sudo -u runner -H env -i "PATH=$user_path" Xvfb @DISPLAY@ -screen 0 @SCREEN@ -nolisten tcp >> "$log" 2>&1 &
    xserver=$!
    sleep 3
    sudo -u runner -H env -i "PATH=$user_path" DISPLAY=@DISPLAY@ bash -c '
      n=0
      while [ "$n" -lt @SHOT_MAX@ ]; do
        sleep @SHOT_EVERY@
        n=$((n + 1))
        import -display "$DISPLAY" -window root "$0/$(printf %03d "$n").png" 2>/dev/null || true
      done' "$shots" &
    shooter=$!
    extra+=("DISPLAY=@DISPLAY@" "VK_ICD_FILENAMES=$(ls /usr/share/vulkan/icd.d/lvp_icd.*.json 2>/dev/null | head -1)")
    # What a desktop login gives the user's programs, as a farm desktop run has it: a runtime
    # directory of their own and a D-Bus session.
    runtime=$(sudo -u runner mktemp -d /tmp/runner-runtime.XXXXXX)
    extra+=("XDG_RUNTIME_DIR=$runtime")
    if command -v dbus-run-session >/dev/null 2>&1; then session=(dbus-run-session --); fi
  fi
  local before_disk before_net
  before_disk=$(disk_used)
  before_net=$(received)
  started=$(date +%s)
  if [ "$who" = root ]; then
    (cd / && bash "$script") >> "$log" 2>&1
    code=$?
  else
    (cd /home/runner && sudo -u runner -H env -i "PATH=$user_path" HOME=/home/runner USER=runner \
      LOGNAME=runner SHELL=/bin/bash TERM=dumb "${extra[@]}" "${session[@]}" bash -l "$script") \
      >> "$log" 2>&1
    code=$?
  fi
  if [ -n "$xserver" ]; then
    kill "$shooter" 2>/dev/null
    pkill -u runner -x Xvfb 2>/dev/null
    xserver=
    [ -n "$runtime" ] && rm -rf "$runtime"
    sudo -u runner -H env -i "PATH=$user_path" HOME=/home/runner aws s3 cp --region "$region" \
      "$shots" "s3://$bucket/results/$run/screenshots-$name/" --recursive --only-show-errors \
      || say "warning: uploading the screenshots failed"
  fi
  say "$(awk -v n="$name" -v c="$code" -v s="$(( $(date +%s) - started ))" \
    -v d="$(( $(disk_used) - before_disk ))" -v r="$(( $(received) - before_net ))" \
    'BEGIN { printf "== step %s: exit %d, %d s, disk +%.2f GiB, downloaded %.1f MiB", n, c, s, d / 1073741824, r / 1048576 }')"
}
code=0
say "== fresh job $run on $(hostname), timeout @TIMEOUT_MIN@ min"
say "$(id)"
@STEPS@
say "== exit code $code"
echo "$code" > "$dir/exit-code"
aws s3 cp --region "$region" "$log" "s3://$bucket/results/$run/job.log" --only-show-errors \
  || echo "warning: uploading the log failed"
aws s3 cp --region "$region" "$dir/exit-code" "s3://$bucket/results/$run/exit-code" \
  --only-show-errors || echo "warning: uploading the exit code failed"
rm -f "/var/console/active/$run"
cat "$log"
exit "$code"
"##;

/// The farm's own preparation, run as SYSTEM first: the AWS CLI (the job fetches the bundle
/// and uploads its results with it; the README does not list it).
const FARM_PREP: &str = r##"$dl = 'C:\console\dl'
New-Item -ItemType Directory -Force -Path $dl | Out-Null
Write-Output 'AWS CLI @AWS_VERSION@ (the farm fetches the bundle and uploads results with it)'
Invoke-WebRequest -UseBasicParsing -Uri '@AWS_URL@' -OutFile "$dl\awscli.msi"
$actual = (Get-FileHash -Algorithm SHA256 -Path "$dl\awscli.msi").Hash.ToLowerInvariant()
if ($actual -ne '@AWS_SHA@') { throw "sha256 mismatch for the AWS CLI: $actual" }
$process = Start-Process -FilePath "$env:SystemRoot\System32\msiexec.exe" -ArgumentList '/i', "$dl\awscli.msi", '/qn', '/norestart' -Wait -PassThru
if (@(0, 3010) -notcontains $process.ExitCode) { exit $process.ExitCode }
"##;

/// The part of a job that runs the steps (inside the job; see [`job`]): the environment, the
/// bundle, then each step's script in a child PowerShell with its time, disk use, and
/// download volume logged; the first failing step ends the job with its status.
const FRESH_BODY: &str = r##"[Environment]::SetEnvironmentVariable('PSModulePath', "$PSHOME\Modules", 'Process')
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$asUser = @AS_USER@
if ($asUser) {
  # The environment SYSTEM made for this run (machine variables, system folders, the user's
  # profile), as in every run of the user.
  $fixed = Get-Content -LiteralPath 'C:\console\tasks\environment.json' -Raw -Encoding UTF8 | ConvertFrom-Json
  foreach ($name in @([Environment]::GetEnvironmentVariables().Keys)) { [Environment]::SetEnvironmentVariable($name, $null) }
  foreach ($property in $fixed.PSObject.Properties) { [Environment]::SetEnvironmentVariable($property.Name, [string]$property.Value) }
  $machinePath = $env:Path
}
function Set-LogonPath {
  # What a new terminal of the user has: the machine's Path, then the user's own entries (rustup
  # adds its bin directory there), read from the user's own hive by the user's own process.
  # Read again before every step, as the README tells the user to open a new terminal.
  $userPath = (Get-ItemProperty -LiteralPath 'HKCU:\Environment' -Name 'Path' -ErrorAction SilentlyContinue).Path
  $env:Path = $machinePath
  if ($userPath) { $env:Path = $machinePath + ';' + [Environment]::ExpandEnvironmentVariables($userPath) }
}
$system = "$env:SystemRoot\System32"
$powershell = "$system\WindowsPowerShell\v1.0\powershell.exe"
$aws = 'C:\Program Files\Amazon\AWSCLIV2\aws.exe'
$run = @RUN@
$bucket = @BUCKET@
$bundle = @BUNDLE@
$runDir = @RUN_DIR@
$files = @RUN_FILES@
$desktop = @DESKTOP@
$results = Join-Path $runDir 'results'
New-Item -ItemType Directory -Force -Path $results | Out-Null
$log = New-Object System.IO.StreamWriter("$files\job.log", $true, (New-Object System.Text.UTF8Encoding $false))
$log.AutoFlush = $true
@SCREEN_LOOP@
function Invoke-Logged([string]$File, [string[]]$Arguments) {
  $ErrorActionPreference = 'Continue'
  $global:LASTEXITCODE = 1
  & $File @Arguments 2>&1 | ForEach-Object { if ($_ -is [System.Management.Automation.ErrorRecord]) { $log.WriteLine($_.Exception.Message) } else { $log.WriteLine("$_") } }
  $LASTEXITCODE
}
function Get-Received {
  $total = 0
  foreach ($nic in [System.Net.NetworkInformation.NetworkInterface]::GetAllNetworkInterfaces()) { $total += $nic.GetIPStatistics().BytesReceived }
  $total
}
function Get-DiskUsed {
  $drive = New-Object System.IO.DriveInfo 'C'
  $drive.TotalSize - $drive.AvailableFreeSpace
}
# The steps: name, script text, fetch the bundle (1), screenshots (1).
$steps = @STEPS@
# Each script starts with this: stop at the first error, no progress bars (they slow downloads
# of Windows PowerShell 5.1 to a crawl), TLS 1.2.
$preamble = "`$ErrorActionPreference = 'Stop'`r`n`$ProgressPreference = 'SilentlyContinue'`r`n[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12`r`n"
$code = 1
try {
  $log.WriteLine('== identity')
  $null = Invoke-Logged "$system\whoami.exe" @('/user', '/groups')
  $log.WriteLine("profile: $env:USERPROFILE")
  if ($asUser) { Set-Location -Path $env:USERPROFILE } else { Set-Location -Path 'C:\' }
  foreach ($step in $steps) {
    $name = $step[0]
    $code = 1
    if ($asUser) { Set-LogonPath }
    $log.WriteLine("== step $name")
    $script = Join-Path $runDir "$name.ps1"
    Set-Content -LiteralPath $script -Value ($preamble + $step[1]) -Encoding UTF8
    if ($step[2] -eq '1') {
      $env:CONSOLE_BUNDLE = Join-Path $runDir 'console.bundle'
      $code = Invoke-Logged $aws @('s3', 'cp', "s3://$bucket/$bundle", $env:CONSOLE_BUNDLE, '--only-show-errors')
      if ($code -ne 0) { throw "fetching the bundle exited with $code" }
    }
    $screens = $null
    if ($desktop -and $step[3] -eq '1') {
      $screens = [PowerShell]::Create()
      $null = $screens.AddScript($screenLoop).AddArgument("$results\screenshots-$name").AddArgument(@SHOT_EVERY@).AddArgument(@SHOT_MAX@)
      $null = $screens.BeginInvoke()
    }
    $diskBefore = Get-DiskUsed
    $received = Get-Received
    $started = Get-Date
    $code = Invoke-Logged $powershell @('-NoProfile', '-NonInteractive', '-File', $script)
    $seconds = ((Get-Date) - $started).TotalSeconds
    if ($screens) { $screens.Stop(); $screens.Dispose() }
    $log.WriteLine(('== step {0}: exit {1}, {2:N0} s, disk +{3:N2} GiB, downloaded {4:N1} MiB' -f $name, $code, $seconds, (((Get-DiskUsed) - $diskBefore) / 1GB), (((Get-Received) - $received) / 1MB)))
    if ($code -ne 0) { break }
  }
} catch {
  $log.WriteLine("error: $_")
} finally {
  $ErrorActionPreference = 'Continue'
  Set-Location -Path 'C:\'
@FINISH_RUN@
}
exit $code
"##;

#[cfg(test)]
mod tests {
    use super::*;

    fn names(steps: &[Step]) -> Vec<&str> {
        steps.iter().map(|s| s.name).collect()
    }

    #[test]
    fn the_steps_are_the_readmes_in_order_and_every_system_step_comes_first() {
        let all = select(Os::Windows, None, None).unwrap();
        assert_eq!(all.len(), STEPS.len());
        let first_user = all.iter().position(|s| s.who == Who::User).unwrap();
        assert!(all[..first_user].iter().all(|s| s.who == Who::System));
        assert!(all[first_user..].iter().all(|s| s.who == Who::User));
        assert_eq!(names(&all)[..3], ["farm", "git", "build-tools"]);
        let jobs = phases(&all).unwrap();
        assert_eq!(jobs.len(), 2, "one job of SYSTEM steps, one of the user's");
        assert_eq!(jobs[0].len(), first_user);
    }

    #[test]
    fn a_system_step_after_a_user_step_is_refused() {
        let mut steps = select(Os::Windows, Some("rustup"), None).unwrap();
        assert_eq!(phases(&steps).unwrap().len(), 1);
        steps.push(STEPS[1]);
        let error = phases(&steps).unwrap_err();
        assert!(error.contains("every SYSTEM step must come first"), "{error}");
        // Starting at a user step (a resumed run) is fine; so is stopping before one.
        assert_eq!(phases(&select(Os::Windows, None, Some("git")).unwrap()).unwrap().len(), 1);
    }

    #[test]
    fn from_and_until_select_by_name() {
        assert_eq!(
            names(&select(Os::Windows, Some("conpty"), Some("build")).unwrap()),
            ["conpty", "vt", "build"]
        );
        assert!(
            select(Os::Windows, Some("nope"), None).unwrap_err().contains("the steps are farm")
        );
        assert!(select(Os::Windows, Some("ci"), Some("git")).is_err());
    }

    #[test]
    fn step_names_and_scripts_are_unique_and_inside_scripts_fresh() {
        let mut seen = std::collections::HashSet::new();
        for step in STEPS {
            assert!(seen.insert(step.name), "{}", step.name);
            if let Origin::File(file) = step.origin {
                assert!(file.ends_with(".ps1") && !file.contains(['/', '\\']), "{file}");
                assert_eq!(step.repo_path().unwrap(), format!("scripts/fresh/{file}"));
            }
        }
        assert!(STEPS.iter().filter(|s| s.bundle).count() == 1, "only the clone needs the bundle");
    }

    #[test]
    fn scripts_get_their_pins_and_a_missing_file_or_placeholder_is_an_error() {
        let farm = STEPS[0].script(Os::Windows, None).unwrap();
        let aws = pins::for_os(Os::Windows).aws_cli;
        assert!(farm.contains(aws.url) && farm.contains(aws.sha256));
        let git = STEPS[1].script(Os::Windows, Some("get '@GIT_URL@' '@GIT_SHA@'")).unwrap();
        let pin = pins::for_os(Os::Windows).windows.unwrap().git;
        assert_eq!(git, format!("get '{}' '{}'", pin.url, pin.sha256));
        assert!(STEPS[1].script(Os::Windows, None).unwrap_err().contains("is missing"));
        assert!(
            STEPS[1]
                .script(Os::Windows, Some("x @NOT_A_PIN@"))
                .unwrap_err()
                .contains("@NOT_A_PIN@")
        );
        // PowerShell's own `@(` and `@{` are not placeholders.
        assert!(STEPS[1].script(Os::Windows, Some("@('a') @{ b = 1 }")).is_ok());
    }

    /// Linux's rustup step downloads the pinned rustup-init and checks its SHA-256, as the
    /// Windows one does: no `curl … | sh`.
    #[test]
    fn the_linux_rustup_step_runs_the_pinned_rustup_init() {
        let text = include_str!("../../../../scripts/fresh/linux/02-rustup.sh");
        assert!(!text.contains("sh.rustup.rs"), "{text}");
        let step = LINUX_STEPS.iter().find(|s| s.name == "rustup").expect("the rustup step");
        let script = step.script(Os::LinuxArm64, Some(text)).unwrap();
        let pin = pins::for_os(Os::LinuxArm64).rustup_init;
        assert!(script.contains(pin.url) && script.contains(pin.sha256), "{script}");
        assert!(script.contains("sha256sum") && script.contains(" -y"), "{script}");
    }

    fn rendered(who: Who) -> String {
        let steps: Vec<(Step, String)> = STEPS
            .iter()
            .filter(|s| s.who == who)
            .map(|s| (*s, s.script(Os::Windows, Some("Write-Output 'it''s'")).unwrap()))
            .collect();
        job(&FreshJob {
            run_id: "20261118-101500-ab12-1",
            bucket: "b",
            region: "eu-north-1",
            bundle: "bundles/c.bundle",
            steps: &steps,
        })
    }

    #[test]
    fn a_job_is_the_ordinary_windows_job_with_the_steps_as_its_work() {
        for who in [Who::System, Who::User] {
            let script = rendered(who);
            assert_eq!(left_placeholder(&script), None, "{who:?}");
            for kept in [
                "Open-RunFile",
                "console-run",
                "C:\\console\\runs",
                "$exitFile",
                "uploading the results",
            ] {
                assert!(script.contains(kept), "{who:?}: {kept}");
            }
        }
        let system = rendered(Who::System);
        assert!(system.contains("$asSystem = $true") && system.contains("$desktop = $false"));
        assert!(system.contains("$asUser = $false"));
        let user = rendered(Who::User);
        assert!(user.contains("$asSystem = $false") && user.contains("$desktop = $true"));
        assert!(user.contains("Interactive"), "the user's steps run in its desktop session");
        assert!(user.contains("$asUser = $true"));
        // A quote in a script is doubled, so a script cannot end the string it is in.
        assert!(user.contains("'Write-Output ''it''''s'''"));
    }

    #[test]
    fn a_job_times_out_at_the_sum_of_its_steps_within_the_limits() {
        let mk = |minutes: &[u32]| -> u32 {
            let steps: Vec<(Step, String)> =
                minutes.iter().map(|m| (Step { minutes: *m, ..STEPS[3] }, String::new())).collect();
            FreshJob { run_id: "r", bucket: "b", region: "r", bundle: "k", steps: &steps }
                .timeout_minutes()
        };
        assert_eq!(mk(&[1]), 5);
        assert_eq!(mk(&[10, 20]), 30);
        assert_eq!(mk(&[100, 100]), MAX_TIMEOUT_MINUTES);
    }

    /// The repository's copy of a step's script (the check reads it from the commit that
    /// travels; the tests from the checkout).
    fn repo_text(step: &Step) -> Option<String> {
        let path = step.repo_path()?;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        Some(std::fs::read_to_string(root.join(path)).expect("the step's script is in the tree"))
    }

    /// M3-05 (F-047 on Linux): root's steps first, then the README's steps as the user; every
    /// script is in `scripts/fresh/linux/`, is the README's command, and fills in.
    #[test]
    fn the_linux_steps_are_the_readmes_and_root_runs_first() {
        let os = Os::LinuxArm64;
        let all = select(os, None, None).unwrap();
        assert_eq!(
            names(&all),
            ["farm", "packages", "rustup", "clone", "bootstrap", "vt", "build", "ci", "dev"]
        );
        assert_eq!(phases(&all).unwrap().len(), 2, "root's job, then the user's");
        assert_eq!(first_user_step(os), "rustup");
        assert_eq!(steps_of(os).iter().filter(|s| s.bundle).count(), 1);
        assert_eq!(names(&select(os, Some("ci"), Some("dev")).unwrap()), ["ci", "dev"]);
        let readme = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../README.md"),
        )
        .expect("README");
        for step in steps_of(os) {
            if let Origin::File(file) = step.origin {
                assert!(file.starts_with("linux/") && file.ends_with(".sh"), "{file}");
            }
            let script = step.script(os, repo_text(step).as_deref()).unwrap();
            assert_eq!(left_placeholder(&script), None, "{}", step.name);
            assert!(!script.contains('\r'), "{}: LF line endings", step.name);
        }
        // The README's own commands, as the README writes them.
        let packages = repo_text(&LINUX_STEPS[1]).unwrap();
        for line in packages.lines().filter(|l| l.starts_with("sudo apt-get install")) {
            assert!(readme.contains(line), "not in the README: {line}");
        }
        // rustup: the README's `sh.rustup.rs | sh -s -- -y` is rustup-init with `-y`; the step
        // runs the same rustup-init, pinned by version and SHA-256 (as on Windows).
        assert!(readme.contains("https://sh.rustup.rs \\| sh -s -- -y"), "the README's rustup");
        let rustup = repo_text(&LINUX_STEPS[2]).unwrap();
        assert!(rustup.contains("\"$dl/rustup-init\" -y"), "{rustup}");
        let farm = LINUX_STEPS[0].script(os, None).unwrap();
        let aws = pins::for_os(os).aws_cli;
        assert!(farm.contains(aws.url) && farm.contains(aws.sha256));
        assert!(farm.contains("useradd -m -s /bin/bash runner"));
    }

    #[test]
    fn the_linux_job_runs_roots_steps_as_root_and_the_users_as_runner() {
        let os = Os::LinuxArm64;
        let render = |who: Who| {
            let steps: Vec<(Step, String)> = LINUX_STEPS
                .iter()
                .filter(|s| s.who == who)
                .map(|s| (*s, s.script(os, Some("echo 'it''s'")).unwrap()))
                .collect();
            linux_job(&FreshJob {
                run_id: "20261123-101500-ab12-1",
                bucket: "b",
                region: "eu-north-1",
                bundle: "bundles/c.bundle",
                steps: &steps,
            })
        };
        for who in [Who::System, Who::User] {
            let script = render(who);
            assert_eq!(left_placeholder(&script), None, "{who:?}");
            assert!(script.contains("s3://$bucket/results/$run/job.log"), "{who:?}");
            assert!(script.contains("/var/console/active/$run"), "{who:?}: the guard sees it");
        }
        let root = render(Who::System);
        assert!(
            root.contains("run_step 'farm' root 0 0") && root.contains("run_step 'packages' root")
        );
        assert!(!root.contains("run_step 'clone'"));
        let user = render(Who::User);
        assert!(
            user.contains("run_step 'clone' user 1 0") && user.contains("run_step 'dev' user 0 1")
        );
        assert!(user.contains("sudo -u runner -H env -i"), "the user's steps as runner");
        // Every step's script is one quoted word, which a quote in it cannot end.
        assert!(user.contains(&sh_quote("set -eo pipefail\necho 'it''s'")));
        // The screenshots are runner's to upload; root uploads its own log only.
        assert!(
            user.contains(
                "sudo -u runner -H env -i \"PATH=$user_path\" HOME=/home/runner aws s3 cp"
            )
        );
    }
}
