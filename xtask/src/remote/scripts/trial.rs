//! The trial build's job (`remote try`; see "Trial builds" in `docs/infra/remote.md`): a
//! release build of the three programs a developer runs, packaged with what they need on the
//! developer's PC.
//!
//! The job is the ordinary Windows job (see [`super::job`]: run files, the user's task,
//! hygiene, unchanged); only the part that runs as the work differs: it runs as
//! `console-runner` on a builder of its own, compiles without the shared compiler cache (no
//! `sccache`, no wrapper of any kind) into a new target directory, and packages:
//!
//! - `console.exe`, `consoled.exe`, `console-host.exe` (release, from the commit that travels);
//! - the pinned ConPTY pair from the image's developer cache, at the place the release programs
//!   look for it (`conpty\<version>\<arch>\` beside them; spec §5.8 MUST 1);
//! - each Visual C++ runtime library the programs import, from the Build Tools'
//!   redistributable files (every other import must be part of Windows, or the job fails);
//! - `SHA256SUMS`: the SHA-256 of every file above, which the download checks.

use super::*;

/// The programs a trial build ships (the binaries of the packages it builds, spec §6.1).
pub const PROGRAMS: [&str; 3] = ["console.exe", "consoled.exe", "console-host.exe"];

/// The name of the package's list of SHA-256 values (`<sha256>  <path>` per line, as
/// `sha256sum` writes it, paths with `/`).
pub const MANIFEST: &str = "SHA256SUMS";

/// The cargo command of a trial build: the three programs, in release mode, from the locked
/// dependencies.
pub fn build_args() -> Vec<String> {
    ["build", "--release", "--locked", "-p", "console", "-p", "consoled", "-p", "console-host"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

/// The directory of the pinned ConPTY pair below the programs' directory (and below the
/// developer cache): `conpty\<version>\x64`, as `console_pty::pin::dir_under` makes it.
pub fn conpty_dir() -> String {
    use console_pty::pin;
    format!(r"conpty\{}\{}", pin::VERSION, pin::X64.arch)
}

/// One trial build's job.
pub struct TrialJob<'a> {
    /// Run ID (names the bundle, the results, and the run's directories).
    pub run_id: &'a str,
    /// Project bucket.
    pub bucket: &'a str,
    /// The command timeout, also the limit of the user's task.
    pub timeout_minutes: u32,
}

/// The job script: the ordinary Windows job whose work part builds and packages.
pub fn job(job: &TrialJob<'_>) -> String {
    use console_pty::pin;
    let common = [
        ("RUN", ps_quote(job.run_id)),
        ("RUN_DIR", ps_quote(&format!(r"{WINDOWS_RUNS}\{}", job.run_id))),
        ("RUN_FILES", ps_quote(&format!(r"{WINDOWS_RUN_FILES}\{}", job.run_id))),
        ("DESKTOP", ps_bool(false)),
    ];
    let programs: Vec<String> = PROGRAMS.iter().map(|p| p.to_string()).collect();
    let mut body_values = common.to_vec();
    body_values.extend([
        ("BUCKET", ps_quote(job.bucket)),
        ("DEV_CACHE", ps_quote(WINDOWS_DEV_CACHE)),
        ("BUILD_ARGS", ps_array(&build_args())),
        ("PROGRAMS", ps_array(&programs)),
        ("CONPTY_DIR", ps_quote(&conpty_dir())),
        ("CONPTY_FILES", ps_array(&[pin::DLL_NAME.to_string(), pin::HOST_NAME.to_string()])),
        ("MANIFEST", ps_quote(MANIFEST)),
        ("FINISH_RUN", PS_FINISH_RUN.to_string()),
    ]);
    let mut values = common.to_vec();
    values.extend([
        ("AS_SYSTEM", ps_bool(false)),
        ("TIMEOUT_MIN", job.timeout_minutes.to_string()),
        ("MIN_FREE_GIB", MIN_FREE_GIB.to_string()),
        ("BUILDER_FULL", BUILDER_FULL.to_string()),
        ("BUILDER_LOST", BUILDER_LOST.to_string()),
        ("STOP_RUNNER", PS_STOP_RUNNER.to_string()),
        ("RUN_FILE", PS_RUN_FILE.to_string()),
        ("DESKTOP_SESSION", PS_DESKTOP_SESSION.to_string()),
        ("NEW_PASSWORD", PS_NEW_PASSWORD.to_string()),
        ("BODY", fill(TRIAL_BODY, &body_values)),
    ]);
    fill(WINDOWS_JOB, &values)
}

/// The part of the job that runs as `console-runner`: the run's environment without any
/// compiler cache, the checkout, the release build, the package, and the upload.
const TRIAL_BODY: &str = r##"[Environment]::SetEnvironmentVariable('PSModulePath', "$PSHOME\Modules", 'Process')
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# The environment SYSTEM made for this run (machine variables, system folders, the user's
# profile), as in every run of the user.
$fixed = Get-Content -LiteralPath 'C:\console\tasks\environment.json' -Raw -Encoding UTF8 | ConvertFrom-Json
foreach ($name in @([Environment]::GetEnvironmentVariables().Keys)) { [Environment]::SetEnvironmentVariable($name, $null) }
foreach ($property in $fixed.PSObject.Properties) { [Environment]::SetEnvironmentVariable($property.Name, [string]$property.Value) }
$aws = 'C:\Program Files\Amazon\AWSCLIV2\aws.exe'
$git = 'C:\Program Files\Git\cmd\git.exe'
$cargo = 'C:\rust\cargo\bin\cargo.exe'
$env:RUSTUP_HOME = 'C:\rust\rustup'
$env:CARGO_HOME = 'C:\rust\cargo'
$env:Path = 'C:\rust\cargo\bin;C:\Program Files\Git\cmd;C:\Program Files\Amazon\AWSCLIV2;' + $env:Path
$env:GIT_CONFIG_GLOBAL = 'C:\console\tasks\empty.gitconfig'
$env:CARGO_TERM_COLOR = 'never'
# No compiler cache: what reaches the developer's PC is compiled here, from this commit's
# source, into a new target directory. No wrapper is named anywhere (the cargo configuration of
# the image is empty and read-only for console-runner).
foreach ($name in 'RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER', 'CARGO_BUILD_RUSTC_WRAPPER', 'CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER') { [Environment]::SetEnvironmentVariable($name, $null) }
# The image's pinned libghostty-vt (console-terminal links it) and ConPTY pair.
$env:CONSOLE_DEV_CACHE = @DEV_CACHE@
$run = @RUN@
$bucket = @BUCKET@
$runDir = @RUN_DIR@
$files = @RUN_FILES@
$work = Join-Path $runDir 'work'
$results = Join-Path $runDir 'results'
$package = Join-Path $results 'package'
$env:CARGO_TARGET_DIR = Join-Path $runDir 'target'
New-Item -ItemType Directory -Force -Path $results | Out-Null
$log = New-Object System.IO.StreamWriter("$files\job.log", $true, (New-Object System.Text.UTF8Encoding $false))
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
function Add-PackageFile([string]$From, [string]$Relative) {
  if (-not (Test-Path -LiteralPath $From -PathType Leaf)) { throw "$From is missing" }
  $to = Join-Path $package $Relative
  New-Item -ItemType Directory -Force -Path (Split-Path -Parent $to) | Out-Null
  Copy-Item -LiteralPath $From -Destination $to
}
$code = 1
try {
  $log.WriteLine('== identity')
  Invoke-Step "$env:SystemRoot\System32\whoami.exe" @('/user', '/groups')
  $log.WriteLine("== fetch $run")
  Invoke-Step $aws @('s3', 'cp', "s3://$bucket/bundles/$run.bundle", "$runDir\src.bundle", '--only-show-errors')
  Invoke-Step $git @('init', '-q', $work)
  Invoke-Step $git @('-C', $work, '-c', 'core.autocrlf=false', 'fetch', '-q', "$runDir\src.bundle", 'HEAD')
  Invoke-Step $git @('-C', $work, '-c', 'core.autocrlf=false', '-c', 'advice.detachedHead=false', 'checkout', '-q', '--detach', 'FETCH_HEAD')
  Remove-Item -Force -Path "$runDir\src.bundle"
  Set-Location -Path $work
  Invoke-Step $git @('log', '-1', '--format=== commit %H %s')
  Invoke-Step 'C:\rust\cargo\bin\rustc.exe' @('--version')
  if (Test-Path -LiteralPath $env:CARGO_TARGET_DIR) { throw "$($env:CARGO_TARGET_DIR) exists before the build" }
  $buildArgs = @BUILD_ARGS@
  $log.WriteLine("== cargo $($buildArgs -join ' ') (no compiler cache, new target directory)")
  $started = Get-Date
  $code = Invoke-Logged $cargo $buildArgs
  $log.WriteLine(("== cargo exited with {0} after {1:N0} s" -f $code, ((Get-Date) - $started).TotalSeconds))
  if ($code -ne 0) { throw "cargo exited with $code" }
  $code = 1
  $log.WriteLine('== package')
  $release = Join-Path $env:CARGO_TARGET_DIR 'release'
  $programs = @PROGRAMS@
  foreach ($program in $programs) { Add-PackageFile (Join-Path $release $program) $program }
  # The pinned ConPTY pair, where the release programs look for it: beside them.
  $conpty = @CONPTY_DIR@
  foreach ($name in @CONPTY_FILES@) { Add-PackageFile (Join-Path (Join-Path $env:CONSOLE_DEV_CACHE $conpty) $name) (Join-Path $conpty $name) }
  # Runtime libraries: every library a program imports is part of Windows, or a Visual C++
  # runtime library, which goes beside the programs (from the Build Tools' redistributable
  # files); anything else fails the build.
  $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
  $vs = "$(@(& $vswhere -products '*' -latest -property installationPath)[0])".Trim()
  $build = Join-Path $vs 'VC\Auxiliary\Build'
  $tools = (Get-Content -LiteralPath "$build\Microsoft.VCToolsVersion.default.txt" | Select-Object -First 1).Trim()
  $dumpbin = Join-Path $vs "VC\Tools\MSVC\$tools\bin\Hostx64\x64\dumpbin.exe"
  $redist = (Get-Content -LiteralPath "$build\Microsoft.VCRedistVersion.default.txt" | Select-Object -First 1).Trim()
  $crt = @(Get-ChildItem -LiteralPath (Join-Path $vs "VC\Redist\MSVC\$redist\x64") -Directory -Filter 'Microsoft.VC*.CRT')[0].FullName
  $log.WriteLine("dumpbin: $dumpbin")
  $log.WriteLine("Visual C++ runtime: $crt")
  foreach ($program in $programs) {
    $global:LASTEXITCODE = 1
    $dump = @(& $dumpbin '/nologo' '/dependents' (Join-Path $release $program))
    if ($LASTEXITCODE -ne 0) { throw "dumpbin exited with $LASTEXITCODE for $program" }
    foreach ($dll in @($dump | ForEach-Object { "$_".Trim() } | Where-Object { $_ -match '^[A-Za-z0-9_.-]+\.dll$' })) {
      if ($dll -match '^(vcruntime|msvcp|concrt|vccorlib|vcomp)\d') {
        if (-not (Test-Path -LiteralPath (Join-Path $package $dll))) { Add-PackageFile (Join-Path $crt $dll) $dll }
        $log.WriteLine("$program imports ${dll}: Visual C++ runtime, shipped beside it")
      } elseif ($dll -match '^(api|ext)-ms-win-' -or (Test-Path -LiteralPath "$env:SystemRoot\System32\$dll" -PathType Leaf)) {
        $log.WriteLine("$program imports ${dll}: part of Windows")
      } else {
        throw "$program imports $dll, which is neither part of Windows nor a Visual C++ runtime library"
      }
    }
  }
  # The SHA-256 of every file of the package, which the download checks.
  $manifest = @(Get-ChildItem -LiteralPath $package -Recurse -File | Sort-Object FullName | ForEach-Object {
    '{0}  {1}' -f (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash.ToLowerInvariant(), $_.FullName.Substring($package.Length + 1).Replace('\', '/')
  })
  [System.IO.File]::WriteAllText((Join-Path $package @MANIFEST@), (($manifest -join "`n") + "`n"))
  $log.WriteLine('== package: ' + @MANIFEST@)
  foreach ($line in $manifest) { $log.WriteLine($line) }
  $code = 0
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

    fn rendered() -> String {
        job(&TrialJob { run_id: "20261119-101500-ab12", bucket: "b", timeout_minutes: 120 })
    }

    /// The work part of the job (the here-string the user's task runs).
    fn body(script: &str) -> &str {
        script.split("$body = @'\n").nth(1).unwrap().split("\n'@\n").next().unwrap()
    }

    #[test]
    fn a_trial_job_is_the_ordinary_windows_job_run_by_the_standard_user() {
        let script = rendered();
        assert_eq!(left_placeholder(&script), None);
        for kept in [
            "Open-RunFile",
            "console-run",
            "C:\\console\\runs",
            "$exitFile",
            "uploading the results",
        ] {
            assert!(script.contains(kept), "{kept}");
        }
        assert!(script.contains("$asSystem = $false") && script.contains("$desktop = $false"));
        assert!(script.contains("-RunLevel Limited"), "a password task of console-runner");
        assert!(script.contains("$timeoutMinutes = 120\n"));
        assert!(!body(&script).lines().any(|line| line.starts_with("'@")));
    }

    #[test]
    fn a_trial_build_uses_no_compiler_cache_and_a_new_target_directory() {
        let script = rendered();
        let body = body(&script);
        // Nothing sets a wrapper or sccache; the wrappers are cleared from the environment.
        assert!(!body.to_ascii_lowercase().contains("sccache"), "no compiler cache");
        assert!(!body.contains("$env:RUSTC_WRAPPER ="));
        assert!(body.contains("foreach ($name in 'RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER', 'CARGO_BUILD_RUSTC_WRAPPER', 'CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER') { [Environment]::SetEnvironmentVariable($name, $null) }"));
        assert!(body.contains("$env:CARGO_TARGET_DIR = Join-Path $runDir 'target'"));
        assert!(body.contains("throw \"$($env:CARGO_TARGET_DIR) exists before the build\""));
        assert!(body.contains(
            "$buildArgs = @('build', '--release', '--locked', '-p', 'console', '-p', 'consoled', '-p', 'console-host')"
        ));
    }

    #[test]
    fn the_package_holds_the_programs_the_pinned_conpty_pair_and_the_runtime() {
        use console_pty::pin;
        let script = rendered();
        assert!(
            script.contains("$programs = @('console.exe', 'consoled.exe', 'console-host.exe')")
        );
        assert_eq!(conpty_dir(), format!(r"conpty\{}\x64", pin::VERSION));
        // Beside the programs, where the release build looks (console_pty::pin::dir_under).
        let under = pin::dir_under(std::path::Path::new(""), &pin::X64);
        assert_eq!(under.to_string_lossy().replace('/', "\\"), conpty_dir());
        assert!(script.contains(&format!("$conpty = '{}'", conpty_dir())));
        assert!(script.contains("foreach ($name in @('conpty.dll', 'OpenConsole.exe'))"));
        assert!(script.contains(
            "throw \"$program imports $dll, which is neither part of Windows nor a Visual C++ runtime library\""
        ));
        assert!(
            script.contains("[System.IO.File]::WriteAllText((Join-Path $package 'SHA256SUMS')")
        );
        // The results (and with them the package) are uploaded by the user's own process.
        assert!(script.contains("@('s3', 'cp', $results, \"s3://$bucket/results/$run/\", '--recursive', '--no-follow-symlinks', '--only-show-errors')"));
    }
}
