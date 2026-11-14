#Requires -Version 7.0
# Integration gate.   pwsh scripts/ci-gate.ps1 [-p crate ...]   (default: workspace default-members)
# fmt -> clippy -D warnings -> nextest -> cargo deny. Stops at the first failure.
$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot
Set-Location $Root
$slot = Join-Path $PSScriptRoot 'cargo-slot.ps1'
$scope = @($args)   # e.g. -p console-blocks -p console-mux
function Step($name, [scriptblock]$cmd) {
  Write-Output "`n=== $name ==="
  & $cmd
  if ($LASTEXITCODE -ne 0) { Write-Output "GATE FAILED at: $name (exit $LASTEXITCODE)"; exit $LASTEXITCODE }
}
Step 'fmt'    { cargo fmt --all --check }
# '--' is quoted: PowerShell would otherwise swallow a bare -- when calling a script with &.
Step 'clippy' { & $slot clippy @scope --all-targets '--' -D warnings }
Step 'tests'  { & $slot nextest run @scope --profile ci --no-tests=warn }
if ((Get-Command cargo-deny -ErrorAction SilentlyContinue) -and (Test-Path deny.toml)) {
  Step 'deny' { cargo deny check licenses advisories bans sources }
} else { Write-Output 'WARN: cargo-deny or deny.toml missing - license gate skipped' }
Write-Output "`nGATE PASSED"
