#Requires -Version 7.0
# SessionStart: stdout is added to Claude's context (also after /compact), so resumes stay grounded.
$Root = if ($env:CLAUDE_PROJECT_DIR) { $env:CLAUDE_PROJECT_DIR } else { (Get-Location).Path }
Write-Output '## Console session context (auto-injected)'
$envFile = Join-Path $Root '.console-dev/env.json'
if (Test-Path $envFile) {
  $c = Get-Content $envFile -Raw | ConvertFrom-Json
  $free = [math]::Floor(([System.IO.DriveInfo]::new([System.IO.Path]::GetPathRoot($c.cache))).AvailableFreeSpace / 1GB)
  Write-Output "Resources: SLOTS=$($c.slots) JOBS=$($c.jobs) WORKERS=$($c.workers) RAM=$($c.ram_gb)GB free_disk_now=${free}GB (min $($c.min_free_gb)GB). Keep code-writing subagents <= WORKERS; they queue for build slots."
} else {
  Write-Output 'Resources: not probed yet - run: pwsh scripts/dev-env-probe.ps1'
}
$status = Join-Path $Root 'docs/progress/STATUS.md'
if (Test-Path $status) {
  Write-Output "`n### docs/progress/STATUS.md (first 60 lines) - re-read fully + the current PLAN before acting"
  Get-Content $status -TotalCount 60
}
$wt = @(git -C $Root worktree list 2>$null).Count
Write-Output "`nGit worktrees present: $wt (merged ones are removed by scripts/disk-gc.ps1)."
exit 0
