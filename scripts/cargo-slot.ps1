#Requires -Version 7.0
# Resource-bounded cargo wrapper.   pwsh scripts/cargo-slot.ps1 <cargo args...>
# - At most $slots concurrent cargo processes machine-wide (named mutexes; released automatically if a process dies).
# - Each slot owns ONE target dir shared by every worktree => disk bounded regardless of worktree count.
# - Caps jobs/test threads, lowers priority, refuses --release unless CONSOLE_ALLOW_RELEASE=1.
$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot
$EnvFile = Join-Path $Root '.console-dev/env.json'
# In a git worktree, use the main checkout's env.json: every worktree shares one slot, so they
# must also share one configuration (jobs, slot size cap). A per-worktree probe would compute a
# smaller cap from the disk free at that moment, and the lowest cap would wipe the shared slot.
try {
  $common = git -C $Root rev-parse --path-format=absolute --git-common-dir 2>$null
  if ($LASTEXITCODE -eq 0 -and $common) {
    $mainEnv = Join-Path (Split-Path -Parent $common) '.console-dev/env.json'
    if (Test-Path $mainEnv) { $EnvFile = $mainEnv }
  }
} catch { }
if (-not (Test-Path $EnvFile)) { & (Join-Path $PSScriptRoot 'dev-env-probe.ps1') | Out-Null }
$cfg = Get-Content $EnvFile -Raw | ConvertFrom-Json

if (($args -contains '--release' -or $args -contains '-r') -and $env:CONSOLE_ALLOW_RELEASE -ne '1') {
  [Console]::Error.WriteLine('cargo-slot: release builds are disabled (disk/RAM). The lead may set CONSOLE_ALLOW_RELEASE=1 for packaging.')
  exit 64
}

function FreeGB { [math]::Floor(([System.IO.DriveInfo]::new([System.IO.Path]::GetPathRoot($cfg.cache))).AvailableFreeSpace / 1GB) }
function DirGB($p) { if (Test-Path $p) { [math]::Floor(((Get-ChildItem $p -Recurse -File -Force -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum) / 1GB) } else { 0 } }

# --- acquire a slot -------------------------------------------------------
$mutex = $null; $slot = 0; $waited = 0
while (-not $mutex) {
  for ($i = 1; $i -le $cfg.slots; $i++) {
    $m = [System.Threading.Mutex]::new($false, "Local\console-dev-slot-$i")
    $got = $false
    try { $got = $m.WaitOne(0) } catch [System.Threading.AbandonedMutexException] { $got = $true }  # previous holder died
    if ($got) { $mutex = $m; $slot = $i; break } else { $m.Dispose() }
  }
  if (-not $mutex) {
    if ($waited % 30 -eq 0) { [Console]::Error.WriteLine("cargo-slot: all $($cfg.slots) build slots busy; waiting...") }
    Start-Sleep -Seconds 2; $waited += 2
  }
}

try {
  $target = Join-Path $cfg.cache "target-slot-$slot"
  New-Item -ItemType Directory -Force $target | Out-Null

  # --- disk guard + bounded slot size (checked at most every 10 min) -------
  $stamp = Join-Path $target '.gc-stamp'
  $last  = if (Test-Path $stamp) { [long](Get-Content $stamp) } else { 0 }
  $now   = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
  if (($now - $last) -gt 600 -or (FreeGB) -lt $cfg.min_free_gb) {
    Set-Content $stamp $now
    $size = DirGB $target
    if ($size -gt $cfg.slot_max_gb -or (FreeGB) -lt $cfg.min_free_gb) {
      [Console]::Error.WriteLine("cargo-slot: slot $slot is ${size}GB (cap $($cfg.slot_max_gb)GB), free $(FreeGB)GB - pruning incremental caches")
      Get-ChildItem $target -Directory -Recurse -Depth 2 -Filter incremental -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
      if ((DirGB $target) -gt $cfg.slot_max_gb) {
        [Console]::Error.WriteLine("cargo-slot: still over cap - wiping slot $slot (dependencies rebuild once)")
        Get-ChildItem $target -Force | Where-Object Name -ne '.gc-stamp' | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
      }
    }
    if ((FreeGB) -lt $cfg.min_free_gb) {
      [Console]::Error.WriteLine("cargo-slot: LOW DISK: $(FreeGB)GB free (< $($cfg.min_free_gb)GB). Run pwsh scripts/disk-gc.ps1, retry once; if still low, stop and report.")
      exit 75
    }
  }

  # --- per-checkout artifact isolation --------------------------------------
  # Cargo names the artifacts of workspace members from their workspace-relative path, so every
  # worktree of this repository maps `console-domain` (etc.) to the same files in the shared
  # target directory, and cargo's mtime-based freshness check then happily reuses another
  # worktree's build. Each checkout therefore gets its own codegen-units value for workspace
  # members (it is part of the artifact hash); third-party packages are pinned to 16 in the
  # root manifest and stay shared. The checkout is the git toplevel of the current directory,
  # so this script can be called from any worktree.
  $checkout = $Root
  try { $top = git rev-parse --show-toplevel 2>$null; if ($LASTEXITCODE -eq 0 -and $top) { $checkout = $top } } catch { }
  $key = ([System.IO.Path]::GetFullPath($checkout)).TrimEnd('\','/').ToLowerInvariant()
  $idsFile = Join-Path $cfg.cache 'checkout-ids.json'
  $idsMutex = [System.Threading.Mutex]::new($false, 'Local\console-dev-checkout-ids')
  try { [void]$idsMutex.WaitOne(30000) } catch [System.Threading.AbandonedMutexException] { }
  try {
    $ids = @{}
    if (Test-Path $idsFile) {
      try { (Get-Content $idsFile -Raw | ConvertFrom-Json).PSObject.Properties | ForEach-Object { $ids[$_.Name] = [int]$_.Value } } catch { }
    }
    if (-not $ids.ContainsKey($key)) {
      $next = 1 + ((@($ids.Values) + 0) | Measure-Object -Maximum).Maximum
      if ($next -gt 239) {
        # Out of fresh ids: reuse those of checkouts that no longer exist.
        foreach ($k in @($ids.Keys)) { if (-not (Test-Path $k)) { $ids.Remove($k) } }
        $used = @($ids.Values); $next = 1; while ($used -contains $next) { $next++ }
        if ($next -gt 239) { [Console]::Error.WriteLine('cargo-slot: more than 239 live checkouts; remove merged worktrees.'); exit 70 }
      }
      $ids[$key] = [int]$next
      $ids | ConvertTo-Json | Set-Content -Encoding utf8 $idsFile
    }
    $cgu = 16 + $ids[$key]
  } finally { $idsMutex.ReleaseMutex(); $idsMutex.Dispose() }
  $env:CARGO_PROFILE_DEV_CODEGEN_UNITS                    = "$cgu"
  $env:CARGO_PROFILE_DEV_BUILD_OVERRIDE_CODEGEN_UNITS     = "$cgu"
  $env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS                = "$cgu"
  $env:CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_CODEGEN_UNITS = "$cgu"

  $env:CARGO_TARGET_DIR     = $target
  $env:CARGO_BUILD_JOBS     = "$($cfg.jobs)"
  $env:NEXTEST_TEST_THREADS = "$($cfg.jobs)"
  $env:RUST_TEST_THREADS    = "$($cfg.jobs)"
  if (-not $env:CONSOLE_INCREMENTAL) { $env:CARGO_INCREMENTAL = '0' } else { $env:CARGO_INCREMENTAL = $env:CONSOLE_INCREMENTAL }
  if (-not $env:CARGO_TERM_COLOR) { $env:CARGO_TERM_COLOR = 'never' }

  [Console]::Error.WriteLine("cargo-slot: slot $slot/$($cfg.slots) jobs=$($cfg.jobs) checkout-id=$($cgu - 16) target=$target")
  # Child processes inherit the priority class on Windows; keeps the desktop and Claude Code responsive.
  # Benchmarks keep normal priority: a lowered priority adds preemption noise to the numbers.
  if ($args.Count -eq 0 -or $args[0] -ne 'bench') { try { (Get-Process -Id $PID).PriorityClass = 'BelowNormal' } catch { } }
  & cargo @args
  $code = $LASTEXITCODE
  exit $code
}
finally {
  $mutex.ReleaseMutex(); $mutex.Dispose()
}
