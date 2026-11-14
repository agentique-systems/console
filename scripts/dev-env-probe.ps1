#Requires -Version 7.0
# Probes machine resources and writes .console-dev/env.json (read by cargo-slot.ps1 and hooks).
# Override any value: $env:SLOTS=1; $env:WORKERS=4; pwsh scripts/dev-env-probe.ps1
$ErrorActionPreference = 'Stop'
$Root  = Split-Path -Parent $PSScriptRoot
$Out   = Join-Path $Root '.console-dev'; New-Item -ItemType Directory -Force $Out | Out-Null

$cores = [Environment]::ProcessorCount
if ($IsWindows) {
  $ramGB = [math]::Floor((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB)
} elseif ($IsMacOS) {
  $ramGB = [math]::Floor([double](sysctl -n hw.memsize) / 1GB)
} else {
  $ramGB = [math]::Floor([double]((Get-Content /proc/meminfo | Select-String 'MemTotal').ToString() -replace '\D','') / 1MB)
}
$cache = if ($env:CONSOLE_DEV_CACHE) { $env:CONSOLE_DEV_CACHE } else { Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'console-dev' }
New-Item -ItemType Directory -Force $cache | Out-Null
$freeGB = [math]::Floor(([System.IO.DriveInfo]::new([System.IO.Path]::GetPathRoot((Resolve-Path $cache).Path))).AvailableFreeSpace / 1GB)

function Clamp($v, $lo, $hi) { [math]::Max($lo, [math]::Min($hi, $v)) }
# Build slots: one per ~6 GB RAM after reserving 4 GB for OS + Claude Code. Compilation is the RAM hog.
$slots   = if ($env:SLOTS)   { [int]$env:SLOTS }   else { Clamp ([math]::Floor(($ramGB - 4) / 6)) 1 3 }
# Jobs are RAM-aware as well: about one rustc per 2 GB of RAM per slot, so a 16 GB machine does not swap.
$jobs    = if ($env:JOBS)    { [int]$env:JOBS }    else { Clamp ([math]::Min([math]::Floor($cores / $slots), [math]::Floor($ramGB / 2 / $slots))) 1 64 }
# Subagents run inside Claude Code and cost little RAM while reasoning/editing; they only queue to compile.
# So fan out wide: 3 code-writing workers per slot, min 4, max 8.
$workers = if ($env:WORKERS) { [int]$env:WORKERS } else { Clamp ($slots * 3) 4 8 }
$minFree = if ($env:MIN_FREE_GB) { [int]$env:MIN_FREE_GB } else { 15 }
$slotMax = if ($env:SLOT_MAX_GB) { [int]$env:SLOT_MAX_GB } else { Clamp ([math]::Floor(($freeGB - $minFree) / ($slots + 1))) 5 40 }

$cfg = [ordered]@{
  generated = (Get-Date).ToUniversalTime().ToString('o')
  os = if ($IsWindows) { 'Windows' } elseif ($IsMacOS) { 'macOS' } else { 'Linux' }
  cores = $cores; ram_gb = $ramGB; free_gb_at_probe = $freeGB
  slots = $slots; jobs = $jobs; workers = $workers
  min_free_gb = $minFree; slot_max_gb = $slotMax
  cache = $cache
}
$cfg | ConvertTo-Json | Set-Content -Encoding utf8 (Join-Path $Out 'env.json')

Write-Output "OS=$($cfg.os) cores=$cores ram=${ramGB}GB free_disk=${freeGB}GB cache=$cache"
Write-Output "SLOTS=$slots JOBS=$jobs WORKERS=$workers SLOT_MAX_GB=$slotMax MIN_FREE_GB=$minFree"
$missing = @('git','rustc','cargo','cargo-nextest','cargo-deny') | Where-Object { -not (Get-Command $_ -ErrorAction SilentlyContinue) }
if ($missing) { Write-Output "MISSING: $($missing -join ', ')" } else { Write-Output 'All core tools present.' }
if ($IsWindows) {
  if (-not (Get-Command link.exe -ErrorAction SilentlyContinue) -and -not (Test-Path "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe")) {
    Write-Output 'MISSING: Visual Studio Build Tools (C++ workload + Windows SDK) - required for the MSVC Rust toolchain and GPUI.'
  }
  try {
    $vol = Get-Volume -DriveLetter ((Resolve-Path $cache).Path.Substring(0,1)) -ErrorAction Stop
    if ($vol.FileSystemType -ne 'ReFS') { Write-Output "NOTE: cache is on $($vol.FileSystemType), not a Dev Drive (ReFS). Builds will be slower under Defender scanning; see SETUP.md." }
  } catch { }
}
if ($ramGB -lt 12) { Write-Output 'WARNING: <12GB RAM - GPUI links are heavy; keep SLOTS=1.' }
if ($freeGB -lt 40) { Write-Output 'WARNING: <40GB free disk - keep SLOTS=1 and run scripts/disk-gc.ps1 often.' }
