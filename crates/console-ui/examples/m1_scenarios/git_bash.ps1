# Scenario G on an EC2 desktop (spec §18): in a Git Bash notebook `(sleep 2; echo done) &`
# finishes its cell at once, and two seconds later "done" appears in a background-output cell,
# not inside any command cell. The window shows the real console.exe with a real daemon; the
# store was seeded with a Git Bash surface by scenarios_desktop.rs (the window has no profile
# picker yet), read through UI Automation, with screenshots.
#
# Started by integration-tests/tests/scenarios_desktop.rs on an EC2 desktop builder only (it
# opens a window, takes the focus, and types). It never runs on a developer's PC.
#
# Settings by environment: M111_EXE, M111_CHANNEL, M111_DATA_DIR, M111_OUT.
# Output: CHECK lines, -Out/g-results.json, -Out/shots/g-*.json. Exit code 0 when every check
# passed, 1 when one failed, 2 when no window.
$Exe = $env:M111_EXE; $Channel = $env:M111_CHANNEL; $DataDir = $env:M111_DATA_DIR; $Out = $env:M111_OUT
if (-not ($Exe -and $Channel -and $DataDir -and $Out)) { [Console]::Out.WriteLine('settings missing'); exit 3 }
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type -Namespace M111 -Name Native -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(System.IntPtr hWnd);
[DllImport("user32.dll")] public static extern bool PostMessage(System.IntPtr hWnd, uint msg, System.IntPtr wParam, System.IntPtr lParam);
'@
$AE = [System.Windows.Automation.AutomationElement]
$Scope = [System.Windows.Automation.TreeScope]
$ShotDir = Join-Path $Out 'shots'
New-Item -ItemType Directory -Force -Path $ShotDir | Out-Null
$script:checks = New-Object System.Collections.ArrayList
$script:proc = $null
$script:win = $null

function Check([string] $what, [bool] $ok, [string] $detail = '') {
  $flat = ($detail -replace "[`r`n`t]+", ' ')
  if ($flat.Length -gt 400) { $flat = $flat.Substring(0, 400) + '...' }
  [void]$script:checks.Add([pscustomobject]@{ scenario = 'G'; what = $what; ok = $ok; detail = $flat })
  [Console]::Out.WriteLine("CHECK`tG`t$(if ($ok) { 'ok' } else { 'FAIL' })`t$what`t$flat")
}
function WaitFor([scriptblock] $condition, [int] $seconds) {
  $deadline = (Get-Date).AddSeconds($seconds)
  while ((Get-Date) -lt $deadline) {
    try { $value = & $condition; if ($value) { return $value } } catch { }
    Start-Sleep -Milliseconds 200
  }
  return $null
}
function ById([string] $id) {
  $c = New-Object System.Windows.Automation.PropertyCondition($AE::AutomationIdProperty, $id)
  return $script:win.FindFirst($Scope::Descendants, $c)
}
function ValueOf($e) {
  if ($null -eq $e) { return $null }
  try { return $e.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value } catch { return $null }
}
function EditorFocused { $e = ById 'console.input-editor'; return ($null -ne $e) -and $e.Current.HasKeyboardFocus }
function Front { [void][M111.Native]::SetForegroundWindow([System.IntPtr]$script:win.Current.NativeWindowHandle); Start-Sleep -Milliseconds 100 }
function TypeText([string] $text) {
  Front
  $escaped = [regex]::Replace($text, '[+^%~(){}\[\]]', { param($m) '{' + $m.Value + '}' })
  [System.Windows.Forms.SendKeys]::SendWait($escaped)
  Start-Sleep -Milliseconds 150
}
function Keys([string] $keys) { Front; [System.Windows.Forms.SendKeys]::SendWait($keys); Start-Sleep -Milliseconds 150 }
function Headers {
  $all = $script:win.FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
  $found = @()
  foreach ($e in $all) {
    if ($e.Current.AutomationId -match '^console\.cell\.([0-9a-f-]+)\.header$') { $found += [pscustomobject]@{ Cell = $Matches[1]; Label = $e.Current.Name } }
  }
  return $found
}
# Every output text of the window, by cell: the cell ID, and what its output element(s) hold.
function Outputs {
  $all = $script:win.FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
  $found = @()
  foreach ($e in $all) {
    if ($e.Current.AutomationId -match '^console\.cell\.([0-9a-f-]+)\.output') { $found += [pscustomobject]@{ Cell = $Matches[1]; Text = (ValueOf $e) } }
  }
  return $found
}
function Shot([string] $name) {
  try {
    $r = $script:win.Current.BoundingRectangle
    $w = [int]$r.Width; $h = [int]$r.Height
    $bitmap = New-Object System.Drawing.Bitmap $w, $h
    $g = [System.Drawing.Graphics]::FromImage($bitmap)
    $g.CopyFromScreen([int]$r.X, [int]$r.Y, 0, 0, $bitmap.Size)
    $stream = New-Object System.IO.MemoryStream
    $bitmap.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bitmap.Dispose()
    $json = @{ name = $name; width = $w; height = $h; png_base64 = [Convert]::ToBase64String($stream.ToArray()) } | ConvertTo-Json -Compress
    [IO.File]::WriteAllText((Join-Path $ShotDir "$name.json"), $json)
  } catch { [Console]::Out.WriteLine("shot $name failed: $_") }
}
# The window is console-gui.exe beside console.exe (ADR-117): console.exe, started without a
# command, starts it detached and returns. The window's process is the one to find.
$Gui = Join-Path (Split-Path -Parent $Exe) 'console-gui.exe'
function StartConsole {
  $launcher = Join-Path $Out 'launch-g.cmd'
  $line = 'start "" "' + $Exe + '" --channel ' + $Channel + ' --data-dir "' + $DataDir + '"'
  $cache = if ($env:CONSOLE_DEV_CACHE) { 'set "CONSOLE_DEV_CACHE=' + $env:CONSOLE_DEV_CACHE + '"' + "`r`n" } else { '' }
  [IO.File]::WriteAllText($launcher, "@echo off`r`n$cache$line`r`n")
  $before = @(Get-Process -Name console-gui -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
  Start-Process -FilePath explorer.exe -ArgumentList ('"' + $launcher + '"')
  $script:proc = WaitFor { Get-Process -Name console-gui -ErrorAction SilentlyContinue | Where-Object { $before -notcontains $_.Id -and $_.Path -eq $Gui } | Select-Object -First 1 } 60
  if ($null -eq $script:proc) { return $false }
  $pidCondition = New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $script:proc.Id)
  $script:win = WaitFor { $AE::RootElement.FindFirst($Scope::Children, $pidCondition) } 60
  return $null -ne $script:win
}
# The largest top-level window of the process (it may own small helper windows).
function ResolveWindow {
  if ($null -eq $script:proc) { return }
  $c = New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $script:proc.Id)
  $best = $null; $area = -1
  foreach ($w in $AE::RootElement.FindAll($Scope::Children, $c)) {
    $r = $w.Current.BoundingRectangle
    if (($r.Width * $r.Height) -gt $area) { $area = $r.Width * $r.Height; $best = $w }
  }
  if ($best) { $script:win = $best }
}
function CloseConsole {
  if ($null -eq $script:proc -or $script:proc.HasExited) { return }
  [void][M111.Native]::PostMessage([System.IntPtr]$script:win.Current.NativeWindowHandle, 0x0010, [System.IntPtr]::Zero, [System.IntPtr]::Zero)
  if (-not $script:proc.WaitForExit(20000)) { Stop-Process -Id $script:proc.Id -Force }
}
function Finish([int] $code) {
  $failed = @($script:checks | Where-Object { -not $_.ok }).Count
  $summary = [pscustomobject]@{ checks = $script:checks; failed = $failed }
  [IO.File]::WriteAllText((Join-Path $Out 'g-results.json'), ($summary | ConvertTo-Json -Depth 4))
  if ($code -eq 0 -and $failed -gt 0) { $code = 1 }
  exit $code
}

if (-not (StartConsole)) { [Console]::Out.WriteLine('no window'); Finish 2 }
# The window opens the seeded surface without a kernel (the first run is the only thing that
# starts one itself): the test starts the kernel through the daemon, as a click on it would.
[IO.File]::WriteAllText((Join-Path $Out 'window.flag'), 'up')
$kernel = WaitFor { Test-Path (Join-Path $Out 'kernel.flag') } 150
Check 'the test started the kernel' ([bool]$kernel)
$header = WaitFor {
  ResolveWindow
  $h = ById 'console.pane.header'
  if ($h -and $h.Current.Name -match 'bash' -and $h.Current.Name -notmatch 'starting|failed|ending|ended|lost') { $h.Current.Name }
} 120
Check 'a Git Bash notebook opens' ($null -ne $header) "$header"
Check 'the input editor has the keyboard focus' ([bool](WaitFor { EditorFocused } 20))
Shot 'g-1-open'
if ($null -eq $header) { CloseConsole; Finish 1 }

$command = '(sleep 2; echo done) &'
TypeText $command
$began = Get-Date
Keys '{ENTER}'
$quoted = 'command: "' + $command + '"'
$cell = WaitFor {
  $h = Headers | Where-Object { $_.Label.Contains($quoted) } | Select-Object -Last 1
  if ($h -and -not ($h.Label -match '(^|, )(running|queued)(,|$)')) { $h }
} 30
$took = ((Get-Date) - $began).TotalSeconds
Check 'the cell finishes at once, before the background job prints' (($null -ne $cell) -and $took -lt 1.8) "after $([Math]::Round($took, 2)) s: $($cell.Label)"
Check 'the run is labelled unverified' (($null -ne $cell) -and $cell.Label -match 'unverified') "$($cell.Label)"
Shot 'g-2-finished'
# Two seconds later "done" has a cell of its own.
$bg = WaitFor {
  $hit = Outputs | Where-Object { $_.Cell -ne $cell.Cell -and $_.Text -match '(?m)^\s*done\s*$' } | Select-Object -First 1
  if ($hit) { $hit }
} 20
Check '"done" appears in a background-output cell' ($null -ne $bg) "$($bg.Text)"
$inCommand = Outputs | Where-Object { $_.Cell -eq $cell.Cell -and $_.Text -match '(?m)^\s*done\s*$' }
Check '"done" is not inside the command cell' ($null -eq $inCommand) ''
Shot 'g-3-background'
CloseConsole
Finish 0
