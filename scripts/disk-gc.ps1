#Requires -Version 7.0
# Reclaims disk safely. Never touches source code or unmerged/dirty work.
$ErrorActionPreference = 'Continue'
$Root = Split-Path -Parent $PSScriptRoot
$cfg  = Get-Content (Join-Path $Root '.console-dev/env.json') -Raw | ConvertFrom-Json
function FreeGB { [math]::Floor(([System.IO.DriveInfo]::new([System.IO.Path]::GetPathRoot($cfg.cache))).AvailableFreeSpace / 1GB) }
Write-Output "free before: $(FreeGB)GB"

# 1. Remove worktrees whose branch is merged into main and which are clean.
git -C $Root worktree prune
$wt = $null
foreach ($line in (git -C $Root worktree list --porcelain)) {
  if ($line -like 'worktree *') { $wt = $line.Substring(9) }
  elseif ($line -like 'branch refs/heads/*') {
    $br = $line.Substring(18)
    if ($br -eq 'main' -or (Resolve-Path $wt).Path -eq (Resolve-Path $Root).Path) { continue }
    git -C $Root merge-base --is-ancestor $br main 2>$null
    if ($LASTEXITCODE -eq 0 -and -not (git -C $wt status --porcelain)) {
      Write-Output "removing merged, clean worktree: $wt ($br)"
      git -C $Root worktree remove $wt; git -C $Root branch -d $br | Out-Null
    }
  }
}

# 2. Incremental caches in idle slots (a slot is busy if its mutex is held).
for ($i = 1; $i -le $cfg.slots; $i++) {
  $m = [System.Threading.Mutex]::new($false, "Local\console-dev-slot-$i")
  $got = $false; try { $got = $m.WaitOne(0) } catch [System.Threading.AbandonedMutexException] { $got = $true }
  if ($got) {
    try {
      $t = Join-Path $cfg.cache "target-slot-$i"
      Get-ChildItem $t -Directory -Recurse -Depth 2 -Filter incremental -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
    } finally { $m.ReleaseMutex() }
  } else { Write-Output "slot $i busy - skipped" }
  $m.Dispose()
}

# 3. Stray target/ dirs created by builds that bypassed cargo-slot.
Get-ChildItem $Root -Directory -Recurse -Depth 3 -Filter target -ErrorAction SilentlyContinue |
  Where-Object { $_.FullName -notlike "$($cfg.cache)*" } | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue

# 4. Extracted registry sources are re-extractable from the .crate cache; fuzz artifacts.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
Remove-Item (Join-Path $cargoHome 'registry/src') -Recurse -Force -ErrorAction SilentlyContinue
Get-ChildItem $Root -Directory -Recurse -Filter artifacts -ErrorAction SilentlyContinue | Where-Object { $_.Parent.Name -eq 'fuzz' } | Remove-Item -Recurse -Force

Write-Output "free after: $(FreeGB)GB"
