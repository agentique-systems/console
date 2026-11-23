# The M3-14 desktop driver (spec §6.10, §13.4, §18 Scenarios P and Q): the real console.exe with
# the real daemon, a PowerShell 7 kernel and a WSL2 kernel in a real distribution, driven like a
# person would, read through UI Automation.
#
# Started by apps/console/tests/wsl_desktop.rs on an EC2 WSL desktop builder only (it opens
# windows, takes the focus, types, clicks, drags, captures the window, and stops WSL). It never
# runs on a developer's PC.
#
#   P  the detected "<distro> (WSL)" profile in the New notebook dialog (p-1-profile); a notebook
#      from it runs the distribution user's shell at Full level, its cells carry the WSL tag;
#      `console show results.csv` inside the distribution attaches a table (p-2-show); the window
#      is closed and opened again: the same shell process ($$) and the same session hosts; then
#      `wsl --shutdown` from the PowerShell notebook: the WSL notebook says "Session ended — WSL
#      stopped" and offers Restart kernel, the daemon and PowerShell go on (p-3-stopped).
#   Q  workspace root C:\src\app: file.txt dragged from Explorer onto the PowerShell notebook
#      gives 'C:\src\app\file.txt', onto the WSL notebook '/mnt/c/src/app/file.txt' (q-1-drop).
#      When nothing arrives from Explorer (on the farm's desktops its drag, driven by synthetic
#      input, has not reached Console's window), the same OLE drag with the file list
#      (CF_HDROP) comes from a small window of this script; the check says which source it was.
#      Ctrl+click on a file:// link printed in the WSL notebook opens the file at its
#      \\wsl.localhost\<distro>\... location (q-2-link).
#
# Output: one line per check (CHECK <tab> scenario <tab> ok|FAIL <tab> what <tab> detail), and
# in -Out: results.json and shots/<name>.json (the window as PNG, base64). Exit code: 0 = every
# check passed, 1 = a check failed, 2 = no window.
#
# Runs under whatever execution policy the machine has; works in Windows PowerShell 5.1.
param(
  [Parameter(Mandatory = $true)] [string] $Exe,
  [Parameter(Mandatory = $true)] [string] $Channel,
  [Parameter(Mandatory = $true)] [string] $DataDir,
  [Parameter(Mandatory = $true)] [string] $Out,
  [Parameter(Mandatory = $true)] [string] $Distro
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type -Namespace M314 -Name Native -MemberDefinition @'
[DllImport("user32.dll")]
public static extern bool SetForegroundWindow(System.IntPtr hWnd);
[DllImport("user32.dll")]
public static extern bool PostMessage(System.IntPtr hWnd, uint msg, System.IntPtr wParam, System.IntPtr lParam);
[DllImport("user32.dll")]
public static extern bool SetCursorPos(int x, int y);
[DllImport("user32.dll")]
public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, System.UIntPtr extra);
[DllImport("user32.dll")]
public static extern void keybd_event(byte vk, byte scan, uint flags, System.UIntPtr extra);
[DllImport("user32.dll")]
public static extern bool MoveWindow(System.IntPtr hWnd, int x, int y, int width, int height, bool repaint);
[DllImport("user32.dll")]
public static extern bool ShowWindow(System.IntPtr hWnd, int command);
[DllImport("user32.dll")]
public static extern System.IntPtr GetForegroundWindow();

// Moves the mouse from (x0, y0) to (x1, y1) on a thread of its own after `delay` ms, hovers,
// and releases the left button: the drag source's modal loop runs on the caller's thread.
public static void DragLater(int x0, int y0, int x1, int y1, int delay) {
  var thread = new System.Threading.Thread(() => {
    System.Threading.Thread.Sleep(delay);
    for (int step = 1; step <= 30; step++) {
      SetCursorPos(x0 + (x1 - x0) * step / 30, y0 + (y1 - y0) * step / 30);
      mouse_event(0x0001, 0, 0, 0, System.UIntPtr.Zero);
      System.Threading.Thread.Sleep(50);
    }
    for (int wiggle = 0; wiggle < 6; wiggle++) {
      SetCursorPos(x1 + wiggle % 2, y1);
      mouse_event(0x0001, 0, 0, 0, System.UIntPtr.Zero);
      System.Threading.Thread.Sleep(100);
    }
    mouse_event(0x0004, 0, 0, 0, System.UIntPtr.Zero);
  });
  thread.IsBackground = true;
  thread.Start();
}
'@

$AE = [System.Windows.Automation.AutomationElement]
$Scope = [System.Windows.Automation.TreeScope]
$Any = [System.Windows.Automation.Condition]::TrueCondition
$ShotDir = Join-Path $Out 'shots'
New-Item -ItemType Directory -Force -Path $ShotDir | Out-Null
$script:checks = New-Object System.Collections.ArrayList
$script:proc = $null
$script:win = $null
$script:started = Get-Date

function Log([string] $text) {
  $at = [int]((Get-Date) - $script:started).TotalSeconds
  [Console]::Out.WriteLine("[$at s] $text")
}

function Check([string] $scenario, [string] $what, [bool] $ok, [string] $detail = '') {
  $flat = ($detail -replace "[`r`n`t]+", ' ')
  if ($flat.Length -gt 400) { $flat = $flat.Substring(0, 400) + '...' }
  [void]$script:checks.Add([pscustomobject]@{ scenario = $scenario; what = $what; ok = $ok; detail = $flat })
  $mark = if ($ok) { 'ok' } else { 'FAIL' }
  [Console]::Out.WriteLine("CHECK`t$scenario`t$mark`t$what`t$flat")
}

function WaitFor([scriptblock] $condition, [int] $seconds) {
  $deadline = (Get-Date).AddSeconds($seconds)
  while ((Get-Date) -lt $deadline) {
    try {
      $value = & $condition
      if ($value) { return $value }
    } catch { }
    Start-Sleep -Milliseconds 250
  }
  return $null
}

function IdIs([string] $id) {
  return New-Object System.Windows.Automation.PropertyCondition($AE::AutomationIdProperty, $id)
}
function ById([string] $id) { return $script:win.FindFirst($Scope::Descendants, (IdIs $id)) }
function Within($element, [string] $id) {
  if ($null -eq $element) { return $null }
  return $element.FindFirst($Scope::Descendants, (IdIs $id))
}
function Matching($root, [string] $pattern) {
  $found = @()
  foreach ($element in $root.FindAll($Scope::Descendants, $Any)) {
    try { if ($element.Current.AutomationId -match $pattern) { $found += $element } } catch { }
  }
  return $found
}
function ValueOf($element) {
  if ($null -eq $element) { return $null }
  try {
    return $element.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value
  } catch { return $null }
}

# The panes of the shown view, left to right: id, element, header, rectangle.
function Panes {
  $panes = @()
  foreach ($element in (Matching $script:win '^console\.pane\.([0-9a-f]{8}-[0-9a-f-]{27})$')) {
    $id = $element.Current.AutomationId.Substring('console.pane.'.Length)
    $header = Within $element 'console.pane.header'
    $panes += [pscustomobject]@{
      Id = $id; Element = $element; Rect = $element.Current.BoundingRectangle
      Header = if ($header) { $header.Current.Name } else { '' }
    }
  }
  return @($panes | Sort-Object { $_.Rect.X }, { $_.Rect.Y })
}
function PaneById([string] $id) { return Panes | Where-Object { $_.Id -eq $id } | Select-Object -First 1 }
function PaneIds { return @(Panes | ForEach-Object { $_.Id }) }
function EditorIn([string] $pane) { $p = PaneById $pane; if ($p) { return Within $p.Element 'console.input-editor' } }
function EditorFocusedIn([string] $pane) { $e = EditorIn $pane; return ($null -ne $e) -and $e.Current.HasKeyboardFocus }
function HeadersIn([string] $pane) {
  $p = PaneById $pane
  if ($null -eq $p) { return @() }
  $found = @()
  foreach ($element in (Matching $p.Element '^console\.cell\.([0-9a-f-]+)\.header$')) {
    [void]($element.Current.AutomationId -match '^console\.cell\.([0-9a-f-]+)\.header$')
    $found += [pscustomobject]@{ Cell = $Matches[1]; Label = $element.Current.Name }
  }
  return $found
}
function HeaderIn([string] $pane, [string] $command) {
  $quoted = 'command: "' + $command + '"'
  return HeadersIn $pane | Where-Object { $_.Label.Contains($quoted) } | Select-Object -Last 1
}
function NoticesIn([string] $pane) {
  $p = PaneById $pane
  if ($null -eq $p) { return @() }
  return @(Matching $p.Element '^console\.cell\.[0-9a-f-]+\.notice$' | ForEach-Object { $_.Current.Name })
}
function OutputElement([string] $pane, [string] $cell) { $p = PaneById $pane; return Within $p.Element "console.cell.$cell.output.0" }
function OutputIn([string] $pane, [string] $cell) { return ValueOf (OutputElement $pane $cell) }

function Front {
  [void][M314.Native]::SetForegroundWindow([System.IntPtr]$script:win.Current.NativeWindowHandle)
  Start-Sleep -Milliseconds 150
}
# SendKeys treats + ^ % ~ ( ) { } [ ] as syntax; each is sent as itself.
function TypeText([string] $text) {
  Front
  $escaped = [regex]::Replace($text, '[+^%~(){}\[\]]', { param($m) '{' + $m.Value + '}' })
  [System.Windows.Forms.SendKeys]::SendWait($escaped)
  Start-Sleep -Milliseconds 150
}
function Keys([string] $keys) {
  Front
  [System.Windows.Forms.SendKeys]::SendWait($keys)
  Start-Sleep -Milliseconds 250
}
function ClickAt([int] $x, [int] $y) {
  [void][M314.Native]::SetCursorPos($x, $y)
  Start-Sleep -Milliseconds 100
  [M314.Native]::mouse_event(0x0002, 0, 0, 0, [System.UIntPtr]::Zero)
  [M314.Native]::mouse_event(0x0004, 0, 0, 0, [System.UIntPtr]::Zero)
  Start-Sleep -Milliseconds 400
}
function ClickCenter($element) {
  $r = $element.Current.BoundingRectangle
  ClickAt ([int]($r.X + $r.Width / 2)) ([int]($r.Y + [Math]::Min($r.Height / 2, 20)))
}
function ClickId([string] $id, [int] $seconds = 10) {
  $element = WaitFor { ById $id } $seconds
  if ($null -eq $element) { Log "no element $id"; return $false }
  ClickCenter $element
  return $true
}
function FocusEditor([string] $pane) {
  $editor = EditorIn $pane
  if ($editor) { ClickCenter $editor }
  return [bool](WaitFor { EditorFocusedIn $pane } 10)
}
function Shot([string] $name) {
  try {
    $r = $script:win.Current.BoundingRectangle
    $w = [int]$r.Width; $h = [int]$r.Height
    $bitmap = New-Object System.Drawing.Bitmap $w, $h
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.CopyFromScreen([int]$r.X, [int]$r.Y, 0, 0, $bitmap.Size)
    $stream = New-Object System.IO.MemoryStream
    $bitmap.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)
    $graphics.Dispose(); $bitmap.Dispose()
    $json = @{ name = $name; width = $w; height = $h; png_base64 = [Convert]::ToBase64String($stream.ToArray()) } |
      ConvertTo-Json -Compress
    [IO.File]::WriteAllText((Join-Path $ShotDir "$name.json"), $json)
    Log "shot $name"
  } catch { Log "shot $name failed: $_" }
}

# console.exe is started through the desktop's shell, as a person starts it (see
# tests/scenarios.ps1: a daemon started from inside this script's job would be refused).
$script:launches = 0
$Gui = Join-Path (Split-Path -Parent $Exe) 'console-gui.exe'
function StartConsole {
  $script:launches += 1
  $launcher = Join-Path $Out "launch-$($script:launches).cmd"
  $line = 'start "" "' + $Exe + '" --channel ' + $Channel + ' --data-dir "' + $DataDir + '"'
  $cache = if ($env:CONSOLE_DEV_CACHE) { 'set "CONSOLE_DEV_CACHE=' + $env:CONSOLE_DEV_CACHE + '"' + "`r`n" } else { '' }
  $guiLog = Join-Path (Join-Path $Out 'logs') "console-gui-$($script:launches).log"
  $log = 'set "CONSOLE_GUI_LOG=' + $guiLog + '"' + "`r`n"
  [IO.File]::WriteAllText($launcher, "@echo off`r`n$cache$log$line`r`n")
  $before = @(Get-Process -Name console-gui -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
  Start-Process -FilePath explorer.exe -ArgumentList ('"' + $launcher + '"')
  $script:proc = WaitFor {
    Get-Process -Name console-gui -ErrorAction SilentlyContinue |
      Where-Object { $before -notcontains $_.Id -and $_.Path -eq $Gui } | Select-Object -First 1
  } 60
  if ($null -eq $script:proc) { Log 'the window (console-gui.exe) did not start'; return $false }
  $pidCondition = New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $script:proc.Id)
  $script:win = WaitFor { $AE::RootElement.FindFirst($Scope::Children, $pidCondition) } 60
  if ($null -eq $script:win) { return $false }
  Start-Sleep -Milliseconds 500
  $area = -1
  foreach ($w in $AE::RootElement.FindAll($Scope::Children, $pidCondition)) {
    $r = $w.Current.BoundingRectangle
    if (($r.Width * $r.Height) -gt $area) { $area = $r.Width * $r.Height; $script:win = $w }
  }
  $bar = WaitFor { ById 'console.status-bar' } 20
  if ($null -eq $bar) {
    $script:proc.Refresh()
    $byHandle = $AE::FromHandle($script:proc.MainWindowHandle)
    if ($byHandle) { $script:win = $byHandle }
    [void](WaitFor { ById 'console.status-bar' } 20)
  }
  return $true
}
function CloseConsole {
  if ($null -eq $script:proc -or $script:proc.HasExited) { return $true }
  [void][M314.Native]::PostMessage([System.IntPtr]$script:win.Current.NativeWindowHandle, 0x0010, [System.IntPtr]::Zero, [System.IntPtr]::Zero)
  if ($script:proc.WaitForExit(20000)) { return $true }
  Stop-Process -Id $script:proc.Id -Force
  return $false
}
# Runs a command in a pane's editor and waits until its cell is finished; returns its header.
function RunIn([string] $pane, [string] $command, [int] $seconds = 90) {
  [void](FocusEditor $pane)
  TypeText $command
  Keys '{ENTER}'
  return WaitFor {
    $header = HeaderIn $pane $command
    if ($header -and -not ($header.Label -match '(^|, )(running|queued)(,|$)')) { $header }
  } $seconds
}
function DumpLogs {
  $files = @()
  $files += Get-ChildItem -Path (Join-Path $Out 'logs') -File -ErrorAction SilentlyContinue
  $files += Get-ChildItem -Path $DataDir -Recurse -File -Include '*.log', '*.txt' -ErrorAction SilentlyContinue
  foreach ($file in $files) {
    [Console]::Out.WriteLine("---- $($file.FullName) ($($file.Length) bytes)")
    Get-Content -Path $file.FullName -Tail 80 -ErrorAction SilentlyContinue | ForEach-Object { [Console]::Out.WriteLine($_) }
  }
}
function Finish([int] $code) {
  $failed = @($script:checks | Where-Object { -not $_.ok }).Count
  if ($code -ne 0 -or $failed -gt 0) { DumpLogs }
  $summary = [pscustomobject]@{ checks = $script:checks; failed = $failed }
  [IO.File]::WriteAllText((Join-Path $Out 'results.json'), ($summary | ConvertTo-Json -Depth 4))
  if ($code -eq 0 -and $failed -gt 0) { $code = 1 }
  Log "done: $failed failed check(s)"
  exit $code
}
# The pane not in $known whose header matches $pattern and says its kernel is up.
function WaitNewPane([string[]] $known, [string] $pattern, [int] $seconds = 240) {
  return WaitFor {
    $p = @(Panes) | Where-Object { $known -notcontains $_.Id } | Select-Object -First 1
    if ($p -and $p.Header -match $pattern -and $p.Header -notmatch 'starting|failed|ending|ended|lost') { $p }
  } $seconds
}
# The session hosts and the daemon of this machine, by PID (a disposable builder).
function HostPids { return @(Get-Process -Name console-host -ErrorAction SilentlyContinue | ForEach-Object { $_.Id } | Sort-Object) }
function DaemonPids { return @(Get-Process -Name consoled -ErrorAction SilentlyContinue | ForEach-Object { $_.Id } | Sort-Object) }

if (-not (StartConsole)) { Log 'no window'; Finish 2 }
$pwshPane = WaitFor { $p = @(Panes) | Select-Object -First 1; if ($p -and $p.Header -match 'pwsh' -and $p.Header -notmatch 'starting') { $p } } 120
if ($null -eq $pwshPane) { Log 'no PowerShell notebook'; Finish 1 }
$pwsh = $pwshPane.Id

# ---- P: WSL2 (spec §6.10, §18 Scenario P) -----------------------------------------------------------
[void](FocusEditor $pwsh)
Keys '^+n'
$dialog = WaitFor { ById 'console.dialog' } 20
$profiles = @(Matching $script:win '^console\.dialog\.profile\.' | ForEach-Object { $_.Current.Name })
$wanted = "$Distro (WSL)"
Check 'P' "the detected profile `"$wanted`" is offered" ($profiles -contains $wanted) ($profiles -join '; ')
Shot 'p-1-profile'
$buttons = @(Matching $script:win '^console\.dialog\.profile\.')
$index = -1
for ($i = 0; $i -lt $buttons.Count; $i++) { if ($buttons[$i].Current.Name -eq $wanted) { $index = $i; break } }
if ($index -lt 0) { Keys '{ESC}'; Finish 1 }
for ($i = 0; $i -lt $index; $i++) { Keys '{RIGHT}' }
Keys '{ENTER}'
$wslPane = WaitNewPane @($pwsh) '\(WSL\)' 300
Check 'P' 'a notebook of the distribution starts' ($null -ne $wslPane) "$(@(Panes | ForEach-Object { $_.Header }) -join ' | ')"
if ($null -eq $wslPane) { Finish 1 }
$wsl = $wslPane.Id
$header = (PaneById $wsl).Header
Check 'P' "it runs the user's shell through the agent, not in fallback mode" (($header -match 'bash') -and ($header -notmatch 'fallback|\(raw\)|prompt level')) $header

$echo = RunIn $wsl 'echo wsl-$((6*7)) $(id -un)'
$label = if ($echo) { $echo.Label } else { '' }
Check 'P' 'a run succeeds, verified (Full level), with the WSL tag' ($label -match 'succeeded' -and $label -match "WSL $Distro" -and $label -notmatch 'unverified') $label
$said = if ($echo) { OutputIn $wsl $echo.Cell } else { '' }
Check 'P' 'the run is the distribution user''s' ($said -match 'wsl-42 runner') $said

$show = RunIn $wsl "printf 'name,duration_ms\nparse,12.4\nrender,8.1\n' > results.csv && console show results.csv"
$showLabel = if ($show) { $show.Label } else { '' }
$items = WaitFor { $found = @(Matching (PaneById $wsl).Element '^console\.item\.[0-9a-f-]+$'); if ($found.Count -gt 0) { $found } } 30
$itemNames = @($items | ForEach-Object { $_.Current.Name }) -join '; '
Check 'P' 'console show inside the distribution attaches an item' ($showLabel -match 'succeeded' -and @($items).Count -ge 1) "$showLabel | $itemNames"
Shot 'p-2-show'

# The kernel survives a quit and reopen of the window: the same shell process, the same hosts.
$pidRun = RunIn $wsl 'echo shell-pid-$$'
$before = if ($pidRun) { [regex]::Match((OutputIn $wsl $pidRun.Cell), 'shell-pid-(\d+)').Groups[1].Value } else { '' }
$hostsBefore = (HostPids) -join ','
$daemonBefore = (DaemonPids) -join ','
Check 'P' 'the window closes' (CloseConsole)
Start-Sleep -Seconds 3
if (-not (StartConsole)) { Log 'no window after the reopen'; Finish 2 }
$back = WaitFor { $p = PaneById $wsl; if ($p -and $p.Header -match 'bash') { $p } } 60
Check 'P' 'the WSL notebook is back' ($null -ne $back) "$(@(Panes | ForEach-Object { $_.Header }) -join ' | ')"
$pidAgain = RunIn $wsl 'echo shell-pid-again-$$'
$after = if ($pidAgain) { [regex]::Match((OutputIn $wsl $pidAgain.Cell), 'shell-pid-again-(\d+)').Groups[1].Value } else { '' }
Check 'P' 'the same kernel runs after the reopen' ($before -ne '' -and $before -eq $after) "before $before, after $after"
Check 'P' 'the same session hosts run' ($hostsBefore -eq ((HostPids) -join ',')) "before $hostsBefore, after $((HostPids) -join ',')"

# `wsl --shutdown` from the PowerShell notebook: the WSL kernel is lost, nothing else is.
$stop = RunIn $pwsh 'wsl.exe --shutdown; "shutdown-done"' 120
Check 'P' 'wsl --shutdown runs in the PowerShell notebook' ($null -ne $stop -and $stop.Label -match 'succeeded') "$(if ($stop) { $stop.Label })"
$ended = WaitFor { if ((@(NoticesIn $wsl) -join ';') -match 'Session ended . WSL stopped') { $true } } 90
Check 'P' 'the WSL notebook says "Session ended — WSL stopped"' ([bool]$ended) "$(@(NoticesIn $wsl) -join '; ')"
$restart = WaitFor { Within (PaneById $wsl).Element "console.pane.$wsl.restart" } 10
Check 'P' 'it offers Restart kernel' (($null -ne $restart) -or ($null -ne (Within (PaneById $wsl).Element "console.pane.$wsl.menu"))) "$((PaneById $wsl).Header)"
Check 'P' 'the daemon is unaffected' ($daemonBefore -eq ((DaemonPids) -join ',')) "before $daemonBefore, after $((DaemonPids) -join ',')"
$native = RunIn $pwsh '"native-ok-" + (6*7)'
Check 'P' 'the PowerShell notebook is unaffected' ($null -ne $native -and (OutputIn $pwsh $native.Cell) -match 'native-ok-42') "$(if ($native) { $native.Label })"
Shot 'p-3-stopped'

# ---- Q: mixed environments (spec §13.4, §18 Scenario Q) -----------------------------------------------
# The WSL notebook starts again (Restart kernel from its menu).
[void](ClickId "console.pane.$wsl.menu")
[void](ClickId 'console.dialog.action.restart-kernel')
$again = WaitFor { if (@(NoticesIn $wsl) -contains 'Kernel restarted') { $p = PaneById $wsl; if ($p.Header -match 'bash' -and $p.Header -notmatch 'starting') { $p } } } 300
Check 'Q' 'the WSL kernel restarts' ($null -ne $again) "$((PaneById $wsl).Header)"

$root = 'C:\src\app'
New-Item -ItemType Directory -Force -Path $root | Out-Null
[IO.File]::WriteAllText((Join-Path $root 'file.txt'), "dropped`n")
# Explorer on the left of the screen, the window on the rest, side by side: both are restored
# first (a maximized window ignores a move; Explorer opens maximized on a small desktop).
$screen = [System.Windows.Forms.Screen]::PrimaryScreen.WorkingArea
Start-Process -FilePath explorer.exe -ArgumentList $root
$explorer = WaitFor {
  foreach ($w in $AE::RootElement.FindAll($Scope::Children, $Any)) {
    if ($w.Current.ClassName -eq 'CabinetWClass' -and $w.Current.Name -match 'app') { return $w }
  }
} 30
Check 'Q' 'Explorer shows the root' ($null -ne $explorer)
if ($null -ne $explorer) {
  $left = [int]($screen.Width * 2 / 5)
  $explorerHandle = [System.IntPtr]$explorer.Current.NativeWindowHandle
  $consoleHandle = [System.IntPtr]$script:win.Current.NativeWindowHandle
  [void][M314.Native]::ShowWindow($explorerHandle, 9)
  [void][M314.Native]::ShowWindow($consoleHandle, 9)
  Start-Sleep -Milliseconds 500
  [void][M314.Native]::MoveWindow($explorerHandle, $screen.X, $screen.Y, $left, $screen.Height, $true)
  [void][M314.Native]::MoveWindow($consoleHandle, $screen.X + $left, $screen.Y, $screen.Width - $left, $screen.Height, $true)
  Start-Sleep -Seconds 1
  Log "screen $($screen.Width)x$($screen.Height); Explorer at $($explorer.Current.BoundingRectangle); the window at $($script:win.Current.BoundingRectangle)"
}
# Explorer shows "file" when it hides known extensions (its default), "file.txt" otherwise.
$listItem = New-Object System.Windows.Automation.PropertyCondition($AE::ControlTypeProperty, [System.Windows.Automation.ControlType]::ListItem)

# Drags file.txt from Explorer onto the pane's body, as a person does with the mouse.
function DragOnto([string] $pane) {
  $item = WaitFor { $explorer.FindAll($Scope::Descendants, $listItem) | Where-Object { $_.Current.Name -match '^file(.txt)?$' } | Select-Object -First 1 } 15
  if ($null -eq $item) { Log 'file.txt is not in Explorer'; return }
  [void][M314.Native]::SetForegroundWindow([System.IntPtr]$explorer.Current.NativeWindowHandle)
  Start-Sleep -Milliseconds 300
  $from = $item.Current.BoundingRectangle
  $to = (PaneById $pane).Rect
  $x0 = [int]($from.X + [Math]::Min($from.Width / 2, 40)); $y0 = [int]($from.Y + $from.Height / 2)
  $x1 = [int]($to.X + $to.Width / 2); $y1 = [int]($to.Y + $to.Height / 3)
  Log "drag from Explorer at ($x0, $y0) to ($x1, $y1)"
  [void][M314.Native]::SetCursorPos($x0, $y0)
  Start-Sleep -Milliseconds 200
  [M314.Native]::mouse_event(0x0002, 0, 0, 0, [System.UIntPtr]::Zero)
  Start-Sleep -Milliseconds 100
  for ($step = 1; $step -le 40; $step++) {
    [void][M314.Native]::SetCursorPos([int]($x0 + ($x1 - $x0) * $step / 40), [int]($y0 + ($y1 - $y0) * $step / 40))
    [M314.Native]::mouse_event(0x0001, 0, 0, 0, [System.UIntPtr]::Zero)
    Start-Sleep -Milliseconds 50
  }
  # Hover a little, as a hand does, so that the target answers a few times before the drop.
  for ($wiggle = 0; $wiggle -lt 6; $wiggle++) {
    [void][M314.Native]::SetCursorPos($x1 + ($wiggle % 2), $y1)
    [M314.Native]::mouse_event(0x0001, 0, 0, 0, [System.UIntPtr]::Zero)
    Start-Sleep -Milliseconds 100
  }
  [M314.Native]::mouse_event(0x0004, 0, 0, 0, [System.UIntPtr]::Zero)
  Start-Sleep -Milliseconds 500
}

# The same drop from a small window of this script: an OLE drag whose data is the file list
# (CF_HDROP), what Explorer offers. `DoDragDrop` answers how the target took it, which tells a
# target that refuses the drop from a source that synthetic input does not drive. A thread of
# its own moves the mouse (`DragLater`); the form closes itself after 20 s whatever happens.
function FormDragOnto([string] $pane) {
  $path = Join-Path $root 'file.txt'
  $to = (PaneById $pane).Rect
  $x1 = [int]($to.X + $to.Width / 2); $y1 = [int]($to.Y + $to.Height / 3)
  $form = New-Object System.Windows.Forms.Form
  $form.Text = 'drag source'
  $form.StartPosition = 'Manual'
  $form.Location = New-Object System.Drawing.Point(20, 300)
  $form.Size = New-Object System.Drawing.Size(220, 120)
  $form.TopMost = $true
  $label = New-Object System.Windows.Forms.Label
  $label.Text = 'file.txt'
  $label.Dock = 'Fill'
  $form.Controls.Add($label)
  $state = @{ Effect = 'not started' }
  $guard = New-Object System.Windows.Forms.Timer
  $guard.Interval = 20000
  $guard.Add_Tick({ $guard.Stop(); $form.Close() })
  $label.Add_MouseDown({
    $data = New-Object System.Windows.Forms.DataObject
    $files = New-Object System.Collections.Specialized.StringCollection
    [void]$files.Add($path)
    $data.SetFileDropList($files)
    $at = [System.Windows.Forms.Cursor]::Position
    [M314.Native]::DragLater($at.X, $at.Y, $x1, $y1, 200)
    $state.Effect = [string]$label.DoDragDrop($data, [System.Windows.Forms.DragDropEffects]::Copy)
    $form.Close()
  })
  $form.Add_Shown({
    $guard.Start()
    $form.Activate()
    $at = $label.PointToScreen((New-Object System.Drawing.Point(40, 30)))
    [void][M314.Native]::SetCursorPos($at.X, $at.Y)
    [M314.Native]::mouse_event(0x0002, 0, 0, 0, [System.UIntPtr]::Zero)
  })
  Log "drag from this script's window to ($x1, $y1)"
  [void]$form.ShowDialog()
  $guard.Dispose(); $form.Dispose()
  # A left button still down (the form closed by the guard) is released.
  [M314.Native]::mouse_event(0x0004, 0, 0, 0, [System.UIntPtr]::Zero)
  Log "the drag from this script's window ended: $($state.Effect)"
  Start-Sleep -Milliseconds 500
}

# A drop on `$pane`: from Explorer, and when nothing arrives from this script's own window.
function DropOn([string] $pane) {
  [void](FocusEditor $pane)
  Keys '^a{DEL}'
  DragOnto $pane
  $text = WaitFor { $v = ValueOf (EditorIn $pane); if ($v) { $v } } 10
  if ($text) { return "Explorer: $text" }
  Log 'nothing arrived from Explorer'
  [void](FocusEditor $pane)
  FormDragOnto $pane
  $text = WaitFor { $v = ValueOf (EditorIn $pane); if ($v) { $v } } 10
  if ($text) { return "this script's window: $text" }
  return ''
}

$pwshText = DropOn $pwsh
Check 'Q' "a drop on PowerShell gives 'C:\src\app\file.txt'" ($pwshText -match ": 'C:\\src\\app\\file\.txt'$") "$pwshText"
$wslText = DropOn $wsl
Check 'Q' "a drop on WSL gives '/mnt/c/src/app/file.txt'" ($wslText -match ": '/mnt/c/src/app/file\.txt'$") "$wslText"
Shot 'q-1-drop'
[void](FocusEditor $wsl)
Keys '^a{DEL}'
[void](FocusEditor $pwsh)
Keys '^a{DEL}'

# Ctrl+click on a file:// link printed in the WSL notebook.
$linkRun = RunIn $wsl 'echo hello > ~/notes.txt; echo file://$HOME/notes.txt'
$linkOutput = if ($linkRun) { OutputElement $wsl $linkRun.Cell }
$before = @(Get-Process -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
if ($linkOutput) {
  $r = $linkOutput.Current.BoundingRectangle
  # The window takes the keyboard first (a click on its status bar): it reads Ctrl from its own
  # keyboard state when the click arrives.
  Front
  $bar = ById 'console.status-bar'
  if ($bar) { ClickCenter $bar }
  $foreground = [M314.Native]::GetForegroundWindow()
  Log "the foreground window is the window: $($foreground -eq [System.IntPtr]$script:win.Current.NativeWindowHandle)"
  $x = [int]($r.X + 30); $y = [int]($r.Y + 8)
  Log "Ctrl+click at ($x, $y) on the output at $r"
  [M314.Native]::keybd_event(0x11, 0, 0, [System.UIntPtr]::Zero)
  Start-Sleep -Milliseconds 200
  ClickAt $x $y
  [M314.Native]::keybd_event(0x11, 0, 2, [System.UIntPtr]::Zero)
}
# Whatever opens the file (Notepad, for `.txt` on the builders) names it on its command line.
$openedIt = {
  Get-CimInstance Win32_Process -ErrorAction SilentlyContinue |
    Where-Object { $before -notcontains $_.ProcessId -and $_.CommandLine -match '\\\\wsl(\.localhost|\$)\\' } |
    Select-Object -First 1
}
$opened = WaitFor $openedIt 15
if ($null -eq $opened -and $linkOutput) {
  # Once more after a plain click on the output itself (the pane then has the mouse and the
  # keyboard), with the left Ctrl key.
  Log 'nothing opened; a plain click on the output, then Ctrl+click again'
  ClickAt $x $y
  [M314.Native]::keybd_event(0xA2, 0x1D, 0, [System.UIntPtr]::Zero)
  Start-Sleep -Milliseconds 200
  ClickAt $x $y
  [M314.Native]::keybd_event(0xA2, 0x1D, 2, [System.UIntPtr]::Zero)
  $opened = WaitFor $openedIt 15
}
$how = if ($opened) { "$($opened.Name): $($opened.CommandLine)" } else { 'nothing opened it' }
Check 'Q' 'Ctrl+click opens the file at its \\wsl.localhost\ location' ($null -ne $opened -and $how -match [regex]::Escape("\\wsl.localhost\$Distro\")) $how
Shot 'q-2-link'
Finish 0
