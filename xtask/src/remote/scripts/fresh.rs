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

/// The steps from `from` to `until` (names; both inclusive; default: first and last).
pub fn select(from: Option<&str>, until: Option<&str>) -> Result<Vec<Step>, String> {
    let find = |name: &str| {
        STEPS.iter().position(|s| s.name == name).ok_or_else(|| {
            let names: Vec<&str> = STEPS.iter().map(|s| s.name).collect();
            format!("no step {name:?}; the steps are {}", names.join(", "))
        })
    };
    let first = from.map(find).transpose()?.unwrap_or(0);
    let last = until.map(find).transpose()?.unwrap_or(STEPS.len() - 1);
    if first > last {
        return Err("--from comes after --until".into());
    }
    Ok(STEPS[first..=last].to_vec())
}

/// The name of the first step of the user.
pub fn first_user_step() -> &'static str {
    STEPS.iter().find(|s| s.who == Who::User).map_or("", |s| s.name)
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

    /// The script that runs: the farm preparation, or `text` (the file's content) with the
    /// pinned downloads filled in. Fails when a placeholder is left or `text` is missing.
    pub fn script(&self, text: Option<&str>) -> Result<String, String> {
        let pins = pins::for_os(Os::Windows);
        let [git, _, vs] = pins.windows.ok_or("no Windows pins")?;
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

/// The first `@NAME@` left in `script`, if any.
fn left_placeholder(script: &str) -> Option<String> {
    script.match_indices('@').find_map(|(i, _)| {
        let name: String =
            script[i + 1..].chars().take_while(|c| c.is_ascii_uppercase() || *c == '_').collect();
        (!name.is_empty() && script[i + 1 + name.len()..].starts_with('@')).then_some(name)
    })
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
        ("AS_SYSTEM", ps_bool(system)),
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
        let all = select(None, None).unwrap();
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
        let mut steps = select(Some("rustup"), None).unwrap();
        assert_eq!(phases(&steps).unwrap().len(), 1);
        steps.push(STEPS[1]);
        let error = phases(&steps).unwrap_err();
        assert!(error.contains("every SYSTEM step must come first"), "{error}");
        // Starting at a user step (a resumed run) is fine; so is stopping before one.
        assert_eq!(phases(&select(None, Some("git")).unwrap()).unwrap().len(), 1);
    }

    #[test]
    fn from_and_until_select_by_name() {
        assert_eq!(
            names(&select(Some("conpty"), Some("build")).unwrap()),
            ["conpty", "vt", "build"]
        );
        assert!(select(Some("nope"), None).unwrap_err().contains("the steps are farm"));
        assert!(select(Some("ci"), Some("git")).is_err());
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
        let farm = STEPS[0].script(None).unwrap();
        let aws = pins::for_os(Os::Windows).aws_cli;
        assert!(farm.contains(aws.url) && farm.contains(aws.sha256));
        let git = STEPS[1].script(Some("get '@GIT_URL@' '@GIT_SHA@'")).unwrap();
        let [pin, _, _] = pins::for_os(Os::Windows).windows.unwrap();
        assert_eq!(git, format!("get '{}' '{}'", pin.url, pin.sha256));
        assert!(STEPS[1].script(None).unwrap_err().contains("is missing"));
        assert!(STEPS[1].script(Some("x @NOT_A_PIN@")).unwrap_err().contains("@NOT_A_PIN@"));
        // PowerShell's own `@(` and `@{` are not placeholders.
        assert!(STEPS[1].script(Some("@('a') @{ b = 1 }")).is_ok());
    }

    fn rendered(who: Who) -> String {
        let steps: Vec<(Step, String)> = STEPS
            .iter()
            .filter(|s| s.who == who)
            .map(|s| (*s, s.script(Some("Write-Output 'it''s'")).unwrap()))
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
}
