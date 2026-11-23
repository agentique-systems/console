//! The trial build's job (`remote try`; see "Trial builds" in `docs/infra/remote.md`): a
//! release build of the four programs a developer runs, packaged with what they need on the
//! developer's PC.
//!
//! The job is the ordinary Windows job (see [`super::job`]: run files, the user's task,
//! hygiene, unchanged); only the part that runs as the work differs: it runs as
//! `console-runner` on a builder of its own, compiles without the shared compiler cache (no
//! `sccache`, no wrapper of any kind) into a new target directory, and packages:
//!
//! - `console.exe` (the command line, which starts the window), `console-gui.exe` (the window),
//!   `consoled.exe`, `console-host.exe` (release, from the commit that travels; ADR-117);
//! - the pinned ConPTY pair from the image's developer cache, at the place the release programs
//!   look for it (`conpty\<version>\<arch>\` beside them; spec §5.8 MUST 1);
//! - each pinned Visual C++ runtime library ([`pins::VC_RUNTIME`]) a shipped file imports, from
//!   the image's Build Tools; every other import must be on [`WINDOWS_DLLS`], or the job fails.
//!
//! The list of the package's files with their SHA-256 ([`KEPT_LIST`]: `commit <id>`, then
//! `<sha256>  <path>` lines) does not go into the package: the job writes it into a third run
//! file, which SYSTEM keeps after the run, and the client reads it through SSM's own report of
//! a later command ([`super::read_kept`]), which no other builder can write.

use super::*;

/// The programs a trial build ships (the binaries of the packages it builds, spec §6.1): the
/// command line, the window it starts (ADR-117), the daemon, and the session host.
pub const PROGRAMS: [&str; 4] =
    ["console.exe", "console-gui.exe", "consoled.exe", "console-host.exe"];

/// The WSL2 agent and the Linux command line a trial build ships (ADR-116): built for
/// `x86_64-unknown-linux-musl` by `xtask wsl-agent`, beside the programs where the session host
/// looks for what it installs (`wsl-agent\<arch>\`). Without them a WSL2 notebook runs in the
/// fallback mode.
pub const WSL_FILES: [&str; 2] =
    [r"wsl-agent\x86_64\console-wsl-agent", r"wsl-agent\x86_64\console"];

/// The cargo command that builds [`WSL_FILES`] (`--out` is added in the job: the release
/// directory).
pub fn wsl_args() -> Vec<String> {
    [
        "run",
        "--release",
        "--locked",
        "-p",
        "xtask",
        "--",
        "wsl-agent",
        "--release",
        "--target",
        "x86_64-unknown-linux-musl",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// The name of the package's list of SHA-256 values on the developer's PC (`<sha256>  <path>`
/// per line, as `sha256sum` writes it, paths with `/`).
pub const MANIFEST: &str = "SHA256SUMS";

/// The run file the job writes the list into (`commit <id>`, then the lines of [`MANIFEST`]);
/// SYSTEM keeps it (see the job's `$keep`).
pub const KEPT_LIST: &str = "package-list";

/// The libraries a shipped file may import from Windows: system libraries of Windows 10 22H2
/// (the oldest Windows Console supports) and the API sets it resolves (the Universal C Runtime
/// and the few core sets the programs use), lower case. A program that imports anything else
/// (and is not satisfied by a pinned Visual C++ runtime library) fails the trial build; a new
/// name joins this list once it is confirmed on Windows 10 22H2.
pub const WINDOWS_DLLS: &[&str] = &[
    "advapi32.dll",
    "bcrypt.dll",
    "bcryptprimitives.dll",
    "cfgmgr32.dll",
    "combase.dll",
    "comctl32.dll",
    "comdlg32.dll",
    "crypt32.dll",
    "d2d1.dll",
    "d3d11.dll",
    "d3d12.dll",
    "d3dcompiler_47.dll",
    "dbghelp.dll",
    "dcomp.dll",
    "dwmapi.dll",
    "dwrite.dll",
    "dxgi.dll",
    "gdi32.dll",
    "icuin.dll",
    "icuuc.dll",
    "imm32.dll",
    "iphlpapi.dll",
    "kernel32.dll",
    "kernelbase.dll",
    "msvcrt.dll",
    "ncrypt.dll",
    "netapi32.dll",
    "ntdll.dll",
    "ole32.dll",
    "oleaut32.dll",
    "powrprof.dll",
    "propsys.dll",
    "psapi.dll",
    "rpcrt4.dll",
    "sechost.dll",
    "secur32.dll",
    "setupapi.dll",
    "shcore.dll",
    "shell32.dll",
    "shlwapi.dll",
    "ucrtbase.dll",
    "uiautomationcore.dll",
    "user32.dll",
    "userenv.dll",
    "uxtheme.dll",
    "version.dll",
    "windowscodecs.dll",
    "winmm.dll",
    "ws2_32.dll",
    "wtsapi32.dll",
    "api-ms-win-core-synch-l1-2-0.dll",
    "api-ms-win-core-winrt-error-l1-1-0.dll",
    "api-ms-win-core-winrt-l1-1-0.dll",
    "api-ms-win-core-winrt-string-l1-1-0.dll",
    "api-ms-win-crt-conio-l1-1-0.dll",
    "api-ms-win-crt-convert-l1-1-0.dll",
    "api-ms-win-crt-environment-l1-1-0.dll",
    "api-ms-win-crt-filesystem-l1-1-0.dll",
    "api-ms-win-crt-heap-l1-1-0.dll",
    "api-ms-win-crt-locale-l1-1-0.dll",
    "api-ms-win-crt-math-l1-1-0.dll",
    "api-ms-win-crt-multibyte-l1-1-0.dll",
    "api-ms-win-crt-process-l1-1-0.dll",
    "api-ms-win-crt-runtime-l1-1-0.dll",
    "api-ms-win-crt-stdio-l1-1-0.dll",
    "api-ms-win-crt-string-l1-1-0.dll",
    "api-ms-win-crt-time-l1-1-0.dll",
    "api-ms-win-crt-utility-l1-1-0.dll",
    "api-ms-win-shcore-scaling-l1-1-1.dll",
];

/// The cargo command of a trial build: the four programs, in release mode, from the locked
/// dependencies.
pub fn build_args() -> Vec<String> {
    [
        "build",
        "--release",
        "--locked",
        "-p",
        "console",
        "-p",
        "console-gui",
        "-p",
        "consoled",
        "-p",
        "console-host",
    ]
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
    let windows: Vec<String> = WINDOWS_DLLS.iter().map(|d| d.to_string()).collect();
    let mut body_values = common.to_vec();
    body_values.extend([
        ("BUCKET", ps_quote(job.bucket)),
        ("DEV_CACHE", ps_quote(WINDOWS_DEV_CACHE)),
        ("BUILD_ARGS", ps_array(&build_args())),
        ("PROGRAMS", ps_array(&programs)),
        ("WSL_ARGS", ps_array(&wsl_args())),
        ("WSL_FILES", ps_array(&WSL_FILES.iter().map(|f| f.to_string()).collect::<Vec<_>>())),
        ("CONPTY_DIR", ps_quote(&conpty_dir())),
        ("CONPTY_FILES", ps_array(&[pin::DLL_NAME.to_string(), pin::HOST_NAME.to_string()])),
        ("WINDOWS_DLLS", ps_array(&windows)),
        ("RUNTIME_DLLS", ps_pairs(pins::VC_RUNTIME)),
        ("VC_REDIST", ps_quote(pins::VC_REDIST)),
        ("KEPT_LIST", ps_quote(KEPT_LIST)),
        ("FINISH_RUN", PS_FINISH_RUN.to_string()),
    ]);
    let mut values = common.to_vec();
    values.extend([
        // A trial build has no scratch volume.
        ("SCRATCH_VOLUME", String::new()),
        ("AS_SYSTEM", ps_bool(false)),
        ("KEEP", ps_quote(KEPT_LIST)),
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
  # The WSL2 agent and the Linux command line, beside the programs (ADR-116).
  $wslArgs = @WSL_ARGS@ + @('--out', $release)
  $log.WriteLine("== cargo $($wslArgs -join ' ')")
  $code = Invoke-Logged $cargo $wslArgs
  if ($code -ne 0) { throw "the WSL2 agent build exited with $code" }
  $code = 1
  foreach ($file in @WSL_FILES@) { Add-PackageFile (Join-Path $release $file) $file }
  # The pinned ConPTY pair, where the release programs look for it: beside them.
  $conpty = @CONPTY_DIR@
  foreach ($name in @CONPTY_FILES@) { Add-PackageFile (Join-Path (Join-Path $env:CONSOLE_DEV_CACHE $conpty) $name) (Join-Path $conpty $name) }
  # Imports: every library a shipped file imports is on the list of Windows 10 22H2 libraries,
  # or a pinned Visual C++ runtime library from the image's Build Tools, which is shipped
  # beside the programs and whose own imports are checked the same way. Anything else fails.
  $windowsDlls = @WINDOWS_DLLS@
  $runtime = @{}
  foreach ($pair in @RUNTIME_DLLS@) { $runtime[$pair[0]] = $pair[1] }
  $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
  $vs = "$(@(& $vswhere -products '*' -latest -property installationPath)[0])".Trim()
  $tools = (Get-Content -LiteralPath (Join-Path $vs 'VC\Auxiliary\Build\Microsoft.VCToolsVersion.default.txt') | Select-Object -First 1).Trim()
  $dumpbin = Join-Path $vs "VC\Tools\MSVC\$tools\bin\Hostx64\x64\dumpbin.exe"
  $crt = Join-Path $vs @VC_REDIST@
  $log.WriteLine("dumpbin: $dumpbin")
  $log.WriteLine("Visual C++ runtime: $crt")
  $pending = New-Object 'System.Collections.Generic.Queue[string]'
  foreach ($program in $programs) { $pending.Enqueue($program) }
  $checked = @{}
  while ($pending.Count -gt 0) {
    $name = $pending.Dequeue()
    if ($checked.ContainsKey($name)) { continue }
    $checked[$name] = $true
    $global:LASTEXITCODE = 1
    $dump = @(& $dumpbin '/nologo' '/dependents' (Join-Path $package $name))
    if ($LASTEXITCODE -ne 0) { throw "dumpbin exited with $LASTEXITCODE for $name" }
    foreach ($dll in @($dump | ForEach-Object { "$_".Trim().ToLowerInvariant() } | Where-Object { $_ -match '^[a-z0-9_.-]+\.dll$' })) {
      if ($runtime.ContainsKey($dll)) {
        if (-not (Test-Path -LiteralPath (Join-Path $package $dll))) {
          Add-PackageFile (Join-Path $crt $dll) $dll
          $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $package $dll)).Hash.ToLowerInvariant()
          if ($hash -ne $runtime[$dll]) { throw "$crt\$dll has SHA-256 $hash, not the pinned $($runtime[$dll])" }
          $pending.Enqueue($dll)
        }
        $log.WriteLine("$name imports ${dll}: Visual C++ runtime (pinned), shipped")
      } elseif ($windowsDlls -contains $dll) {
        $log.WriteLine("$name imports ${dll}: Windows")
      } else {
        throw "$name imports $dll, which is neither on the list of Windows 10 22H2 libraries nor a pinned Visual C++ runtime library"
      }
    }
  }
  # The list of the package's files: the commit, then the SHA-256 of every file. It goes to
  # the run file SYSTEM keeps (opened as it is: SYSTEM holds it), not into the package.
  $commit = "$(& $git -C $work rev-parse HEAD)".Trim()
  if ($commit -notmatch '^[0-9a-f]{40}$') { throw "git rev-parse HEAD said '$commit'" }
  $manifest = @(Get-ChildItem -LiteralPath $package -Recurse -File | Sort-Object FullName | ForEach-Object {
    '{0}  {1}' -f (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash.ToLowerInvariant(), $_.FullName.Substring($package.Length + 1).Replace('\', '/')
  })
  $listText = "commit $commit`n" + ($manifest -join "`n") + "`n"
  $listBytes = [System.Text.Encoding]::ASCII.GetBytes($listText)
  $listStream = New-Object System.IO.FileStream((Join-Path $files @KEPT_LIST@), 'Open', 'Write', 'ReadWrite')
  $listStream.SetLength(0)
  $listStream.Write($listBytes, 0, $listBytes.Length)
  $listStream.Dispose()
  $log.WriteLine('== package list (kept by SYSTEM)')
  foreach ($line in $listText.TrimEnd("`n").Split("`n")) { $log.WriteLine($line) }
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
            "$buildArgs = @('build', '--release', '--locked', '-p', 'console', '-p', 'console-gui', '-p', 'consoled', '-p', 'console-host')"
        ));
    }

    #[test]
    fn the_package_holds_the_programs_the_pinned_conpty_pair_and_the_runtime() {
        use console_pty::pin;
        let script = rendered();
        assert!(script.contains(
            "$programs = @('console.exe', 'console-gui.exe', 'consoled.exe', 'console-host.exe')"
        ));
        // The WSL2 agent and the Linux command line, built by `xtask wsl-agent` into the
        // release directory and packaged beside the programs.
        assert!(script.contains(
            "$wslArgs = @('run', '--release', '--locked', '-p', 'xtask', '--', 'wsl-agent', '--release', '--target', 'x86_64-unknown-linux-musl') + @('--out', $release)"
        ));
        assert!(script.contains(
            r"foreach ($file in @('wsl-agent\x86_64\console-wsl-agent', 'wsl-agent\x86_64\console')) { Add-PackageFile (Join-Path $release $file) $file }"
        ));
        assert_eq!(conpty_dir(), format!(r"conpty\{}\x64", pin::VERSION));
        // Beside the programs, where the release build looks (console_pty::pin::dir_under).
        let under = pin::dir_under(std::path::Path::new(""), &pin::X64);
        assert_eq!(under.to_string_lossy().replace('/', "\\"), conpty_dir());
        assert!(script.contains(&format!("$conpty = '{}'", conpty_dir())));
        assert!(script.contains("foreach ($name in @('conpty.dll', 'OpenConsole.exe'))"));
        // The results (and with them the package) are uploaded by the user's own process.
        assert!(script.contains("@('s3', 'cp', $results, \"s3://$bucket/results/$run/\", '--recursive', '--no-follow-symlinks', '--only-show-errors')"));
    }

    #[test]
    fn every_import_is_on_the_windows_list_or_a_pinned_runtime_library_shipped_and_checked() {
        let script = rendered();
        let body = body(&script);
        let windows: Vec<String> = WINDOWS_DLLS.iter().map(|d| d.to_string()).collect();
        assert!(body.contains(&format!("$windowsDlls = {}", ps_array(&windows))));
        assert!(body.contains(&format!("foreach ($pair in {})", ps_pairs(pins::VC_RUNTIME))));
        assert!(body.contains(&format!("$crt = Join-Path $vs '{}'", pins::VC_REDIST)));
        // No lookup in the builder's System32 and no name patterns: two explicit lists.
        assert!(!body.contains("System32\\$dll") && !body.contains("-ms-win-' -or"));
        assert!(body.contains(
            "throw \"$name imports $dll, which is neither on the list of Windows 10 22H2 libraries nor a pinned Visual C++ runtime library\""
        ));
        // A shipped runtime library is hashed against its pin and its own imports are checked.
        assert!(body.contains("if ($hash -ne $runtime[$dll]) { throw"));
        assert!(body.contains("$pending.Enqueue($dll)"));
        assert!(
            body.contains(
                "$dump = @(& $dumpbin '/nologo' '/dependents' (Join-Path $package $name))"
            )
        );
        // The list: lower case, sorted, unique; what the programs import today is on it.
        for dll in WINDOWS_DLLS {
            assert_eq!(*dll, dll.to_ascii_lowercase());
            assert!(dll.ends_with(".dll"));
        }
        let mut sorted = WINDOWS_DLLS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), WINDOWS_DLLS.len());
        for imported in
            ["kernel32.dll", "icuuc.dll", "dcomp.dll", "api-ms-win-crt-runtime-l1-1-0.dll"]
        {
            assert!(WINDOWS_DLLS.contains(&imported), "{imported}");
        }
        for (name, sha) in pins::VC_RUNTIME {
            assert_eq!(*name, name.to_ascii_lowercase());
            assert_eq!(sha.len(), 64);
            assert!(!WINDOWS_DLLS.contains(name), "{name} is shipped, not taken from Windows");
        }
    }

    #[test]
    fn the_list_goes_to_the_run_file_system_keeps_not_into_the_package() {
        let script = rendered();
        let body = body(&script);
        // The SYSTEM part opens the third run file before the user has access, and keeps it.
        assert!(script.contains(&format!("$keep = '{KEPT_LIST}'")));
        let opened =
            script.find("if ($keep) { $keepFile = Open-RunFile (Join-Path $files $keep) }");
        let granted = script.find("/grant 'console-runner:(OI)(CI)M'");
        assert!(opened.unwrap() < granted.unwrap());
        assert!(script.contains("$kept = Read-RunFile $keepFile 0"));
        assert!(
            script.contains("[System.IO.File]::WriteAllBytes(\"C:\\console\\kept\\$run\", $kept)")
        );
        // The user's part writes the commit and the hashes into that run file, as it is.
        assert!(body.contains(&format!(
            "$listStream = New-Object System.IO.FileStream((Join-Path $files '{KEPT_LIST}'), 'Open', 'Write', 'ReadWrite')"
        )));
        assert!(
            body.contains("$listText = \"commit $commit`n\" + ($manifest -join \"`n\") + \"`n\"")
        );
        assert!(!body.contains("Join-Path $package 'SHA256SUMS'"), "not in the package");
        // Other jobs keep nothing.
        let plain = super::super::job(&Job {
            os: Os::Windows,
            run_id: "r",
            bucket: "b",
            region: "x",
            program: Program::Cargo,
            cargo_args: &["check".to_string()],
            prepare: &[],
            as_system: false,
            desktop: None,
            user_manager: false,
            wsl: false,
            timeout_minutes: 30,
            scratch_gib: None,
        });
        assert!(plain.contains("$keep = ''\n"));
        // The client reads it through SSM: a short SYSTEM script, its file SYSTEM's own.
        let read = read_kept("20261119-101500-ab12");
        assert_eq!(left_placeholder(&read), None);
        assert!(read.contains("$path = Join-Path 'C:\\console\\kept' '20261119-101500-ab12'"));
        assert!(read.contains(&format!("Write-Output '{KEPT_BEGIN}'")));
        assert!(read.contains(&format!("Write-Output '{KEPT_END}'")));
        assert!(read.contains("[System.IO.File]::Delete($path)"));
    }
}
