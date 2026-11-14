#Requires -Version 7.0
# Reclaims disk safely. Never touches source code or unmerged/dirty work.
#   pwsh scripts/disk-gc.ps1              prune merged worktrees, incremental caches, stray target
#                                         dirs, and (only while no build runs) extracted registry sources
#   pwsh scripts/disk-gc.ps1 -WipeSlots   ONLY empty every build slot, waiting up to 10 minutes for
#                                         each to be idle; everything rebuilds once. Use after a
#                                         toolchain or profile change leaves unreachable artifacts.
param([switch]$WipeSlots)
$ErrorActionPreference = 'Continue'
$Root = Split-Path -Parent $PSScriptRoot
# From a worktree, use the main checkout's configuration (see cargo-slot.ps1).
$envFile = Join-Path $Root '.console-dev/env.json'
try {
  $common = git -C $Root rev-parse --path-format=absolute --git-common-dir 2>$null
  if ($LASTEXITCODE -eq 0 -and $common) {
    $mainRoot = Split-Path -Parent $common
    if (Test-Path (Join-Path $mainRoot '.console-dev/env.json')) { $Root = $mainRoot; $envFile = Join-Path $mainRoot '.console-dev/env.json' }
  }
} catch { }
$cfg  = Get-Content $envFile -Raw | ConvertFrom-Json
function FreeGB { [math]::Floor(([System.IO.DriveInfo]::new([System.IO.Path]::GetPathRoot($cfg.cache))).AvailableFreeSpace / 1GB) }
Write-Output "free before: $(FreeGB)GB"

# Takes every slot mutex (waiting up to $waitMs each). Returns the held mutexes, or $null if one was busy.
function Lock-Slots([int]$waitMs) {
  $held = @()
  for ($i = 1; $i -le $cfg.slots; $i++) {
    $m = [System.Threading.Mutex]::new($false, "Local\console-dev-slot-$i")
    $got = $false; try { $got = $m.WaitOne($waitMs) } catch [System.Threading.AbandonedMutexException] { $got = $true }
    if ($got) { $held += $m } else { $m.Dispose(); foreach ($h in $held) { $h.ReleaseMutex(); $h.Dispose() }; return $null }
  }
  return ,$held
}
function Unlock-Slots($held) { foreach ($h in $held) { $h.ReleaseMutex(); $h.Dispose() } }

if ($WipeSlots) {
  $held = Lock-Slots 600000
  if ($null -eq $held) { Write-Output 'a slot stayed busy for 10 minutes - nothing wiped'; exit 1 }
  try {
    for ($i = 1; $i -le $cfg.slots; $i++) {
      $t = Join-Path $cfg.cache "target-slot-$i"
      Write-Output "wiping slot $i"
      Get-ChildItem $t -Force -ErrorAction SilentlyContinue | Where-Object Name -ne '.gc-stamp' | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
    }
  } finally { Unlock-Slots $held }
  Write-Output "free after: $(FreeGB)GB"
  exit 0
}

# 1. Remove worktrees whose branch is merged into main and which are clean. Locked worktrees
#    (a running agent holds the lock) are never touched: a freshly started worker has no commits
#    and a clean tree, and would otherwise look "merged".
git -C $Root worktree prune
$wt = $null; $locked = $false; $entries = @()
foreach ($line in (git -C $Root worktree list --porcelain) + '') {
  if ($line -like 'worktree *') { $wt = $line.Substring(9); $locked = $false; $br = $null }
  elseif ($line -like 'branch refs/heads/*') { $br = $line.Substring(18) }
  elseif ($line -like 'locked*') { $locked = $true }
  elseif ($line -eq '' -and $wt) { $entries += [pscustomobject]@{ Path = $wt; Branch = $br; Locked = $locked }; $wt = $null }
}
foreach ($e in $entries) {
  if (-not $e.Branch -or $e.Branch -eq 'main' -or $e.Locked) { continue }
  if ((Resolve-Path $e.Path).Path -eq (Resolve-Path $Root).Path) { continue }
  git -C $Root merge-base --is-ancestor $e.Branch main 2>$null
  if ($LASTEXITCODE -eq 0 -and -not (git -C $e.Path status --porcelain)) {
    Write-Output "removing merged, clean worktree: $($e.Path) ($($e.Branch))"
    git -C $Root worktree remove $e.Path; git -C $Root branch -d $e.Branch | Out-Null
  }
}

# 2. Stray target/ dirs created by builds that bypassed cargo-slot (main checkout only).
#    An editor's rust-analyzer builds into the repo-local target/ too. Deleting that under a
#    running rust-analyzer only makes it rebuild the whole workspace (more CPU and disk churn,
#    and it disturbs the person using the editor), so it is left alone while one is running.
$stray = Get-ChildItem $Root -Directory -Recurse -Depth 3 -Filter target -ErrorAction SilentlyContinue |
  Where-Object { $_.FullName -notlike "$($cfg.cache)*" -and $_.FullName -notlike '*\.claude\worktrees\*' }
if ($stray -and (Get-Process rust-analyzer -ErrorAction SilentlyContinue)) {
  Write-Output "rust-analyzer is running - left alone: $(($stray | ForEach-Object FullName) -join ', ')"
} else {
  $stray | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
}

# 3. Only while no build is running: incremental caches, and extracted registry sources (they are
#    re-extracted from the .crate cache on the next build; deleting them under a running rustc
#    would break that build).
$held = Lock-Slots 0
if ($null -eq $held) {
  Write-Output 'a build is running - skipped incremental caches and registry sources'
} else {
  try {
    for ($i = 1; $i -le $cfg.slots; $i++) {
      $t = Join-Path $cfg.cache "target-slot-$i"
      Get-ChildItem $t -Directory -Recurse -Depth 2 -Filter incremental -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
    }
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
    Remove-Item (Join-Path $cargoHome 'registry/src') -Recurse -Force -ErrorAction SilentlyContinue
  } finally { Unlock-Slots $held }
}

# 4. Fuzz artifacts in the main checkout.
Get-ChildItem $Root -Directory -Recurse -Depth 4 -Filter artifacts -ErrorAction SilentlyContinue | Where-Object { $_.Parent.Name -eq 'fuzz' } | Remove-Item -Recurse -Force

Write-Output "free after: $(FreeGB)GB"
