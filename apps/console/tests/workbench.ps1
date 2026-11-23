# The M2-03 desktop driver (spec §3.1, §3.9, §3.10, §10.4; Scenarios L and M): the real
# console.exe with the real daemon, PowerShell 7 and Git Bash kernels, driven like a person would,
# read through UI Automation.
#
# Started by apps/console/tests/workbench.rs on an EC2 desktop builder only (it opens windows,
# takes the focus, types, clicks and captures the window). It never runs on a developer's PC.
#
# What it does, in one window session and one reopened one:
#   S  side by side: Ctrl+Shift+N, "Git Bash": a second notebook to the right of PowerShell; a
#      command runs in each; Alt+Left / Alt+Right move the focus between them.
#   C  a program's clipboard write (spec §12.2, OSC 52): a PowerShell one-liner asks first in a
#      bar at the bottom of its pane that takes no focus; Alt+A and a command typed ahead go to
#      the editor and answer nothing; Shift+F6 reaches the bar, Tab and Enter deny, and the
#      kernel session asks no more; a Git Bash printf asks, an Invoke (UI Automation) and a
#      click on Allow within the grace time answer nothing and move no focus, a click after it
#      allows once for the kernel session, the window writes the text, and the next write goes
#      without asking. The builder's clipboard is read back after each step.
#   R  resize by keyboard: Alt+Shift+Right widens the focused pane.
#   M  Scenario M: `exit` in PowerShell, then Restart kernel (the notebook's menu): a "Kernel
#      restarted" cell, execution numbers from 1, the last working directory, earlier cells kept.
#   C2 the restarted kernel asks again from a command that keeps running: Ctrl+Shift+F6 from
#      its live cell reaches the question, Alt+A allows.
#   L  Scenario L: a second view shows the Git Bash notebook too; closing the first view lists
#      PowerShell as exclusive (Keep running / End) and Git Bash as unaffected; Keep running
#      leaves PowerShell detached.
#   P  persistence: the closed view is reopened, the Git Bash pane focused, the window closed and
#      opened again: the same view, panes, widths, and focused pane come back.
#   K  the keyboard alone (spec §3.1, §8.3, §8.5, F-018), no click from here on: the command
#      palette (Ctrl+Shift+P) lists commands with their keys; a workspace and a view are created
#      from it; PowerShell and Git Bash notebooks open from Ctrl+Shift+N, a split with
#      Alt+Shift+S; the focus moves (Alt+arrows, Shift+F6, F6), a pane is resized, a command
#      runs; a running program takes the keyboard, Escape leaves it, Ctrl+Shift+Up enters it
#      again, the palette opens over it and "Send the next key to the program" gives it an
#      Escape; the view is closed through its dialog. Then a keymap file: one notice for its
#      bad entry, its keys apply (F1 opens the palette, which shows Ctrl+Alt+W for Close view).
#
#   W  (-Scenario W, a run of its own) the realistic workflow of spec §17 M2: one workspace with four
#      notebooks: an API server (a Python HTTP server on a port), a test loop (PowerShell calling
#      the server every two seconds), a plain shell, and notes (`nvim notes.md` with unsaved
#      text). The window is closed and opened again, then the daemon is killed and the window
#      starts a new one: every console-host, the server, the nvim, and the kernels must be the
#      same processes (PID and start time), the server must answer as the same process, the loop's
#      output must be complete with no gap, and nvim must still hold its unsaved text. Screenshots
#      are taken before and after each restart.
#
#   B  (-Scenario B, a run of its own) Scenario B of spec §18 and the notes of F-025: a fixture crate's
#      `cargo test` fails, the cell is edited to `cargo test parser` and run in place, the run history
#      and the earlier run's output, the two runs compared side by side and as a diff; a Markdown
#      cell inserted, rendered, edited, moved, and another inserted above it.
#
#   S  (-Scenario S, a run of its own, started by tests/scale.rs) Spike S in the window (spec §1.5
#      M-06): the notebooks tests/scale.rs wrote into the store (-ScaleViews), each scrolled with the
#      wheel up from its end, taken to its start, scrolled down from there, and probed (one notch to
#      the pane's pixels changing). The parts' times go to phases.txt in -Out, for the window's
#      frame log (CONSOLE_FRAME_LOG).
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
  [Parameter(Mandatory = $true)] [string] $Repo,
  [Parameter(Mandatory = $true)] [string] $Out,
  # '' runs the workbench scenarios above; 'W' runs the realistic workflow, 'H' the huge output,
  # 'B' iterating and notes (see below).
  [string] $Scenario = '',
  # The size of Scenario H's flood, in MB.
  [int] $FloodMb = 1000,
  # Scenario B: the builder's Rust toolchain for the kernel (CARGO_HOME and RUSTUP_HOME).
  [string] $CargoHome = '',
  [string] $RustupHome = '',
  # Scenario S: the notebooks to scroll, comma-separated, each `<view id>=<name>=<last cell>`.
  [string] $ScaleViews = ''
)
$ErrorActionPreference = 'Stop'
# The clipboard question's grace time in this run, in milliseconds (console --clipboard-grace-ms;
# the product's is 750): long enough that a click right after the question appears lands within it.
$ClipboardGrace = 3000
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type -Namespace M203 -Name Native -MemberDefinition @'
[DllImport("user32.dll")]
public static extern bool SetForegroundWindow(System.IntPtr hWnd);
[DllImport("user32.dll")]
public static extern bool PostMessage(System.IntPtr hWnd, uint msg, System.IntPtr wParam, System.IntPtr lParam);
[DllImport("user32.dll")]
public static extern bool SetCursorPos(int x, int y);
[DllImport("user32.dll")]
public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, System.UIntPtr extra);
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
  if ($flat.Length -gt 400) { $flat = $flat.Substring(0, 400) + '…' }
  [void]$script:checks.Add([pscustomobject]@{ scenario = $scenario; what = $what; ok = $ok; detail = $flat })
  $mark = if ($ok) { 'ok' } else { 'FAIL' }
  [Console]::Out.WriteLine("CHECK`t$scenario`t$mark`t$what`t$flat")
}

# A requirement that a later package makes a check: reported with the evidence (KNOWN when it is
# not met, or not run), not counted as a failure.
function Known([string] $scenario, [string] $what, [bool] $ok, [string] $detail = '') {
  $flat = ($detail -replace "[`r`n`t]+", ' ')
  if ($flat.Length -gt 400) { $flat = $flat.Substring(0, 400) + '…' }
  [void]$script:checks.Add([pscustomobject]@{ scenario = $scenario; what = $what; ok = $true; known = (-not $ok); detail = $flat })
  $mark = if ($ok) { 'ok' } else { 'KNOWN' }
  [Console]::Out.WriteLine("CHECK`t$scenario`t$mark`t$what`t$flat")
}

function WaitFor([scriptblock] $condition, [int] $seconds) {
  $deadline = (Get-Date).AddSeconds($seconds)
  while ((Get-Date) -lt $deadline) {
    try {
      $value = & $condition
      if ($value) { return $value }
    } catch { }
    Start-Sleep -Milliseconds 200
  }
  return $null
}

function IdIs([string] $id) {
  return New-Object System.Windows.Automation.PropertyCondition($AE::AutomationIdProperty, $id)
}

function ById([string] $id) {
  return $script:win.FindFirst($Scope::Descendants, (IdIs $id))
}

function Within($element, [string] $id) {
  if ($null -eq $element) { return $null }
  return $element.FindFirst($Scope::Descendants, (IdIs $id))
}

# Every element below $root whose AutomationId matches $pattern.
function Matching($root, [string] $pattern) {
  $found = @()
  foreach ($element in $root.FindAll($Scope::Descendants, $Any)) {
    if ($element.Current.AutomationId -match $pattern) { $found += $element }
  }
  return $found
}

function ValueOf($element) {
  if ($null -eq $element) { return $null }
  try {
    return $element.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value
  } catch { return $null }
}

# The panes of the shown view, left to right then top to bottom: id, element, header, rectangle.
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

function PaneById([string] $id) {
  return Panes | Where-Object { $_.Id -eq $id } | Select-Object -First 1
}

function EditorFocusedIn([string] $pane) {
  $p = PaneById $pane
  if ($null -eq $p) { return $false }
  $editor = Within $p.Element 'console.input-editor'
  return ($null -ne $editor) -and $editor.Current.HasKeyboardFocus
}

# The cell headers of a pane: cell ID and accessible label (spec §8.5).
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

function OutputIn([string] $pane, [string] $cell) {
  $p = PaneById $pane
  return ValueOf (Within $p.Element "console.cell.$cell.output.0")
}

function Front {
  [void][M203.Native]::SetForegroundWindow([System.IntPtr]$script:win.Current.NativeWindowHandle)
  Start-Sleep -Milliseconds 100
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

function ClickCenter($element) {
  $r = $element.Current.BoundingRectangle
  [void][M203.Native]::SetCursorPos([int]($r.X + $r.Width / 2), [int]($r.Y + [Math]::Min($r.Height / 2, 20)))
  Start-Sleep -Milliseconds 100
  [M203.Native]::mouse_event(0x0002, 0, 0, 0, [System.UIntPtr]::Zero)
  [M203.Native]::mouse_event(0x0004, 0, 0, 0, [System.UIntPtr]::Zero)
  Start-Sleep -Milliseconds 400
}

function ClickId([string] $id, [int] $seconds = 10) {
  $element = WaitFor { ById $id } $seconds
  if ($null -eq $element) { Log "no element $id"; return $false }
  ClickCenter $element
  return $true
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
# The window is console-gui.exe beside console.exe (ADR-117): console.exe, started without a
# command, starts it detached and returns. The window's process is the one to find.
$Gui = Join-Path (Split-Path -Parent $Exe) 'console-gui.exe'
function StartConsole {
  $script:launches += 1
  $launcher = Join-Path $Out "launch-$($script:launches).cmd"
  # A longer grace time for the clipboard question, so that a click can land within it.
  $line = 'start "" "' + $Exe + '" --channel ' + $Channel + ' --data-dir "' + $DataDir + '" --clipboard-grace-ms ' + $ClipboardGrace
  $cache = if ($env:CONSOLE_DEV_CACHE) { 'set "CONSOLE_DEV_CACHE=' + $env:CONSOLE_DEV_CACHE + '"' + "`r`n" } else { '' }
  # The window's own log (GPUI's accessibility activation among it), dumped on a failure.
  $guiLog = Join-Path (Join-Path $Out 'logs') "console-gui-$($script:launches).log"
  $log = 'set "CONSOLE_GUI_LOG=' + $guiLog + '"' + "`r`n"
  # The window's frame log (a build with console-ui's feature `profile`), when the test asked.
  if ($env:CONSOLE_FRAME_LOG) { $log += 'set "CONSOLE_FRAME_LOG=' + $env:CONSOLE_FRAME_LOG + '"' + "`r`n" }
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
  # The process may own small helper windows too: the main window is the largest one.
  Start-Sleep -Milliseconds 500
  $area = -1
  foreach ($w in $AE::RootElement.FindAll($Scope::Children, $pidCondition)) {
    $r = $w.Current.BoundingRectangle
    Log "window of the process: '$($w.Current.Name)' $r"
    if (($r.Width * $r.Height) -gt $area) { $area = $r.Width * $r.Height; $script:win = $w }
  }
  # The accessibility tree appears a frame after the first query. When it does not, say what
  # UI Automation sees, and look for the window again by its handle.
  $bar = WaitFor { ById 'console.status-bar' } 20
  if ($null -eq $bar) {
    $children = @($script:win.FindAll($Scope::Children, $Any)).Count
    Log "no accessibility tree under the window ($children children, framework '$($script:win.Current.FrameworkId)', handle $($script:win.Current.NativeWindowHandle)); looking again"
    $script:proc.Refresh()
    $byHandle = $AE::FromHandle($script:proc.MainWindowHandle)
    if ($byHandle) { $script:win = $byHandle }
    $bar = WaitFor { ById 'console.status-bar' } 20
    Log "after looking again: $(if ($bar) { 'the tree is there' } else { 'still no tree' })"
  }
  return $true
}

function CloseConsole {
  if ($null -eq $script:proc -or $script:proc.HasExited) { return $true }
  [void][M203.Native]::PostMessage([System.IntPtr]$script:win.Current.NativeWindowHandle, 0x0010, [System.IntPtr]::Zero, [System.IntPtr]::Zero)
  if ($script:proc.WaitForExit(20000)) { return $true }
  # Only the process this script started.
  Stop-Process -Id $script:proc.Id -Force
  return $false
}

# Runs a command in a pane's editor and waits until its cell is finished; returns its header.
function RunIn([string] $pane, [string] $command, [int] $seconds = 60) {
  [void](WaitFor { EditorFocusedIn $pane } 15)
  TypeText $command
  Keys '{ENTER}'
  return WaitFor {
    $header = HeaderIn $pane $command
    if ($header -and -not ($header.Label -match '(^|, )(running|queued)(,|$)')) { $header }
  } $seconds
}

function DumpLogs {
  try {
    if ($script:win) { [Console]::Out.WriteLine("daemon status: " + (ById 'console.status-bar.daemon').Current.Name) }
  } catch { }
  $files = @()
  $files += Get-ChildItem -Path (Join-Path $Out 'logs') -File -ErrorAction SilentlyContinue
  $files += Get-ChildItem -Path $DataDir -Recurse -File -Include '*.log', '*.txt' -ErrorAction SilentlyContinue
  foreach ($file in $files) {
    [Console]::Out.WriteLine("---- $($file.FullName) ($($file.Length) bytes)")
    Get-Content -Path $file.FullName -Tail 60 -ErrorAction SilentlyContinue | ForEach-Object { [Console]::Out.WriteLine($_) }
  }
}

function Finish([int] $code) {
  $failed = @($script:checks | Where-Object { -not $_.ok }).Count
  $known = @($script:checks | Where-Object { $_.known }).Count
  if ($code -ne 0 -or $failed -gt 0) { DumpLogs }
  $summary = [pscustomobject]@{ checks = $script:checks; failed = $failed; known = $known }
  [IO.File]::WriteAllText((Join-Path $Out 'results.json'), ($summary | ConvertTo-Json -Depth 4))
  if ($code -eq 0 -and $failed -gt 0) { $code = 1 }
  Log "done: $failed failed check(s), $known known"
  exit $code
}

function KernelsText {
  $kernels = ById 'console.status-bar.kernels'
  if ($kernels) { return $kernels.Current.Name } else { return '' }
}

# The sidebar entry of a view by its name: its view ID.
function ViewIdNamed([string] $name) {
  foreach ($element in (Matching $script:win '^console\.sidebar\.view\.([0-9a-f-]+)$')) {
    $label = $element.Current.Name
    if ($label -eq $name -or $label -eq "$name, shown") {
      return $element.Current.AutomationId.Substring('console.sidebar.view.'.Length)
    }
  }
  return $null
}

& git init -q $Repo
if ($LASTEXITCODE -ne 0) { Log "git init failed"; Finish 1 }
# ---- helpers of W and H: notebooks made and found by their pane IDs ---------------------------------
# The pane that is not one of $known, once its PowerShell kernel is up.
function WaitNewPane([string[]] $known, [int] $seconds = 180) {
  return WaitFor {
    $p = @(Panes) | Where-Object { $known -notcontains $_.Id } | Select-Object -First 1
    if ($p -and $p.Header -match 'pwsh|powershell' -and $p.Header -notmatch 'starting|failed|ending|ended|lost') { $p }
  } $seconds
}
function PaneIds { return @(Panes | ForEach-Object { $_.Id }) }
# A click on the pane's input editor; true once it has the keyboard.
function FocusEditor([string] $pane) {
  $p = PaneById $pane
  $editor = if ($p) { Within $p.Element 'console.input-editor' }
  if ($editor) { ClickCenter $editor }
  return [bool](WaitFor { EditorFocusedIn $pane } 10)
}
# The live screen of the pane's running program.
function LiveOf([string] $pane) {
  $p = PaneById $pane
  if ($null -eq $p) { return $null }
  return Matching $p.Element '^console\.run\.[0-9a-f-]+\.screen$' | Select-Object -First 1
}
# A click on the live screen, which gives the running program the keyboard.
function FocusLive([string] $pane) {
  $screen = LiveOf $pane
  if ($screen) { ClickCenter $screen }
  return ($null -ne $screen)
}
# In the open "New notebook" dialog, the arrow keys to the profile whose name matches, then Enter.
function ChooseProfile([string] $pattern) {
  $buttons = @(Matching $script:win '^console\.dialog\.profile\.')
  $index = -1
  for ($i = 0; $i -lt $buttons.Count; $i++) {
    if ($buttons[$i].Current.Name -match $pattern) { $index = $i; break }
  }
  if ($index -lt 0) { Log "no profile matches $pattern"; return $false }
  for ($i = 0; $i -lt $index; $i++) { Keys '{RIGHT}' }
  Keys '{ENTER}'
  return $true
}

# ---- W: the realistic workflow (spec §17 M2) ------------------------------------------------------
# One workspace, four PowerShell notebooks in a 2 x 2 layout: the API server (left, top), the notes
# (left, bottom), the test loop (right, top), the plain shell (right, bottom). Then the window is
# closed and opened, then the daemon is killed and the window starts a new one. This block ends
# the script. It reads processes (Get-Process) and ends only the daemon of its own channel, on a
# disposable builder.
if ($Scenario -eq 'W') {
  $ticks = 200
  $port = 8765
  $tickLog = Join-Path $Repo 'tick.log'
  $server = @'
import http.server, os, time
START = repr(time.time())
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = ("pid=%d start=%s" % (os.getpid(), START)).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *args):
        pass
print("api server pid", os.getpid(), flush=True)
http.server.ThreadingHTTPServer(("127.0.0.1", 8765), H).serve_forever()
'@
  $loop = @'
param([int] $Count = 200)
$log = Join-Path $PSScriptRoot 'tick.log'
for ($i = 1; $i -le $Count; $i++) {
  $t = [DateTime]::UtcNow.ToString('HH:mm:ss.fff')
  try {
    $r = Invoke-WebRequest -UseBasicParsing -Uri 'http://127.0.0.1:8765/' -TimeoutSec 5
    $line = "tick $i $($r.StatusCode) $($r.Content.Trim()) loop-pid=$PID t=$t"
  } catch {
    $line = "tick $i FAILED loop-pid=$PID t=$t $($_.Exception.Message)"
  }
  $line
  Add-Content -Path $log -Value $line
  Start-Sleep -Seconds 2
}
'@
  [IO.File]::WriteAllText((Join-Path $Repo 'server.py'), $server)
  [IO.File]::WriteAllText((Join-Path $Repo 'loop.ps1'), $loop)

  # Runs a command in a notebook and returns the first match of $pattern in its output.
  function Say([string] $pane, [string] $command, [string] $pattern) {
    $h = RunIn $pane $command
    if (-not $h) { return $null }
    return WaitFor { $o = OutputIn $pane $h.Cell; if ($o -match $pattern) { $Matches[0] } } 20
  }
  function Api {
    try {
      return (Invoke-WebRequest -UseBasicParsing -Uri "http://127.0.0.1:$port/" -TimeoutSec 5).Content.Trim()
    } catch { return "unreachable: $($_.Exception.Message)" }
  }
  function TickLines {
    if (-not (Test-Path $tickLog)) { return @() }
    return @(Get-Content -Path $tickLog -ErrorAction SilentlyContinue)
  }
  # The processes that must survive both restarts: name/PID -> start time.
  function Survivors {
    $set = @{}
    foreach ($p in (Get-Process -Name 'console-host', 'python', 'nvim' -ErrorAction SilentlyContinue)) {
      try { $set["$($p.ProcessName)/$($p.Id)"] = $p.StartTime.ToUniversalTime().Ticks } catch { }
    }
    return $set
  }
  function Missing($before, $after) {
    return @($before.Keys | Where-Object { -not $after.ContainsKey($_) -or $after[$_] -ne $before[$_] })
  }
  function Daemons {
    $path = Join-Path (Split-Path $Exe) 'consoled.exe'
    return @(Get-Process -Name consoled -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $path })
  }
  # Saves nvim's buffer to a file other than notes.md (in nvim's directory, the repository), from
  # insert mode (Ctrl+O runs one command and returns to insert mode): the buffer stays unsaved,
  # and the file shows what it holds. `silent` keeps the message from asking for Enter.
  function SaveCopy([string] $notes, [string] $name) {
    [void](FocusLive $notes)
    Keys '^o'
    TypeText ":silent w! $name"
    Keys '{ENTER}'
    $file = Join-Path $Repo $name
    [void](WaitFor { Test-Path $file } 15)
    if (Test-Path $file) { return (Get-Content -Path $file -Raw) } else { return '' }
  }
  # Everything a restart must not change.
  function Verify([string] $stage, $before) {
    $now = Survivors
    $gone = Missing $before.Survivors $now
    Check 'W' "${stage}: every console-host, the API server and nvim are the same processes" ($gone.Count -eq 0) "before: $(($before.Survivors.Keys | Sort-Object) -join ' '); gone: $($gone -join ' ')"
    $api = Api
    Check 'W' "${stage}: the API server still answers, as the same process" ($api -eq $before.Api) "$api (before: $($before.Api))"
    $ticksNow = (TickLines).Count
    Check 'W' "${stage}: the test loop kept going" ($ticksNow -gt $before.Ticks) "$($before.Ticks) -> $ticksNow tick lines"
    $sameIds = ((PaneIds | Sort-Object) -join ',') -eq (($before.Panes | Sort-Object) -join ',')
    $broken = @(Panes | Where-Object { $_.Header -match 'ended|lost|failed' })
    Check 'W' "${stage}: the same four notebooks, none lost" ((@(Panes).Count -eq 4) -and $sameIds -and ($broken.Count -eq 0)) "$(@(Panes) | ForEach-Object { $_.Header })"
    [void](FocusEditor $shell)
    $kept = Say $shell '$wstate' 'kept-across-restarts'
    Check 'W' "${stage}: the plain shell keeps its variable" ($null -ne $kept) "$kept"
    $pidNow = Say $shell '"w-shell-pid=$PID"' 'w-shell-pid=\d+'
    Check 'W' "${stage}: and is the same kernel process" ($pidNow -eq $before.ShellPid) "$pidNow (before: $($before.ShellPid))"
    $text = SaveCopy $notes "unsaved-$stage.txt"
    Check 'W' "${stage}: the notes editor still holds its unsaved text" ($text -match 'unsaved-notes-w') "$text"
    Check 'W' "${stage}: and notes.md was never written" (-not (Test-Path (Join-Path $Repo 'notes.md')))
    Check 'W' "${stage}: nvim still fills its pane" ($null -ne (Within (PaneById $notes).Element 'console.pane.full-screen'))
  }

  # --- the API server: the first notebook
  if (-not (StartConsole)) { Log 'no window'; Finish 2 }
  $apiPane = WaitFor {
    $p = @(Panes)
    if ($p.Count -eq 1 -and $p[0].Header -match 'pwsh|powershell' -and $p[0].Header -notmatch 'starting|failed|ending|ended|lost') { $p[0].Id }
  } 180
  Check 'W' 'the default view shows one PowerShell notebook' ($null -ne $apiPane) "$(@(Panes) | ForEach-Object { $_.Header })"
  if ($null -eq $apiPane) { [void](CloseConsole); Finish 1 }
  [void](RunIn $apiPane "Set-Location '$Repo'")
  [void](RunIn $apiPane 'python server.py' 15)
  $apiUp = WaitFor { $a = Api; if ($a -match '^pid=\d+ start=') { $a } } 60
  Check 'W' 'the API server answers on its port' ($null -ne $apiUp) "$apiUp"

  # --- the test loop: a notebook to the right
  Keys '^+n'
  [void](WaitFor { ById 'console.dialog' } 10)
  [void](ChooseProfile 'PowerShell')
  $loopPane = (WaitNewPane @($apiPane)).Id
  Check 'W' 'a second notebook opens for the test loop' ($null -ne $loopPane)
  [void](FocusEditor $loopPane)
  [void](RunIn $loopPane "Set-Location '$Repo'")
  [void](RunIn $loopPane ".\loop.ps1 $ticks" 10)
  $loopStarted = WaitFor { if ((TickLines).Count -ge 3) { $true } } 60
  Check 'W' 'the test loop calls the server every two seconds' ([bool]$loopStarted) "$((TickLines | Select-Object -First 2) -join ' | ')"

  # --- the plain shell: split below the test loop
  [void](FocusEditor $loopPane)
  Keys '%+s'
  $shell = (WaitNewPane @($apiPane, $loopPane)).Id
  Check 'W' 'a third notebook opens for the plain shell' ($null -ne $shell)
  [void](FocusEditor $shell)
  [void](RunIn $shell "Set-Location '$Repo'")
  [void](RunIn $shell '$wstate = ''kept-across-restarts''')
  $shellPid = Say $shell '"w-shell-pid=$PID"' 'w-shell-pid=\d+'
  Check 'W' 'the shell reports its process ID' ($null -ne $shellPid) "$shellPid"

  # --- the notes: split below the API server
  [void](FocusLive $apiPane)
  Keys '%+s'
  $notes = (WaitNewPane @($apiPane, $loopPane, $shell)).Id
  Check 'W' 'a fourth notebook opens for the notes' ($null -ne $notes)
  if (-not ($apiPane -and $loopPane -and $shell -and $notes)) { Shot 'w-w0-failed'; [void](CloseConsole); Finish 1 }
  [void](FocusEditor $notes)
  [void](RunIn $notes "Set-Location '$Repo'")
  TypeText 'nvim notes.md'
  Keys '{ENTER}'
  $full = WaitFor { Within (PaneById $notes).Element 'console.pane.full-screen' } 30
  Check 'W' 'nvim fills the notes pane' ($null -ne $full)
  Start-Sleep -Milliseconds 1500
  TypeText 'iunsaved-notes-w'
  Start-Sleep -Seconds 1
  $text = SaveCopy $notes 'unsaved-before.txt'
  Check 'W' 'nvim holds typed text that is not saved (checked by writing a copy)' (($text -match 'unsaved-notes-w') -and -not (Test-Path (Join-Path $Repo 'notes.md'))) "$text"

  # --- the state before the restarts
  $before = @{
    Survivors = Survivors; Api = (Api); Ticks = (TickLines).Count; Panes = (PaneIds)
    ShellPid = $shellPid; Daemon = @((Daemons) | ForEach-Object { $_.Id })
  }
  $hosts = @($before.Survivors.Keys | Where-Object { $_ -like 'console-host/*' }).Count
  $pythons = @($before.Survivors.Keys | Where-Object { $_ -like 'python/*' }).Count
  $nvims = @($before.Survivors.Keys | Where-Object { $_ -like 'nvim/*' }).Count
  Check 'W' 'four session hosts, a Python server and nvim are running' (($hosts -ge 4) -and ($pythons -ge 1) -and ($nvims -ge 1)) "$(($before.Survivors.Keys | Sort-Object) -join ' ')"
  Check 'W' 'one daemon serves them' ($before.Daemon.Count -eq 1) "$($before.Daemon -join ' ')"
  [void](FocusLive $notes)
  Start-Sleep -Seconds 2
  Shot 'w-w1-before-gui-restart'

  # --- the GUI closes and opens again
  Check 'W' 'the window closes by itself' (CloseConsole)
  Start-Sleep -Seconds 8
  $whileClosed = (TickLines).Count
  Check 'W' 'while no window is open, the loop and the server go on' (($whileClosed -gt $before.Ticks) -and ((Api) -eq $before.Api)) "$($before.Ticks) -> $whileClosed"
  if (-not (StartConsole)) { Check 'W' 'the window opens again' $false; Finish 2 }
  $four = WaitFor { $p = @(Panes); if ($p.Count -eq 4 -and @($p | Where-Object { $_.Header -match 'starting|reconnect' }).Count -eq 0) { $p } } 60
  Check 'W' 'the window shows the same layout' ($null -ne $four) "$(@(Panes) | ForEach-Object { $_.Header })"
  Start-Sleep -Seconds 3
  Shot 'w-w2-after-gui-restart'
  Verify 'gui' $before
  Shot 'w-w3-gui-checked'

  # --- the daemon is killed
  $old = @(Daemons)
  $beforeKill = @{
    Survivors = Survivors; Api = (Api); Ticks = (TickLines).Count; Panes = (PaneIds)
    ShellPid = $shellPid
  }
  Check 'W' 'the daemon to kill is the one of this run' ($old.Count -eq 1) "$(($old | ForEach-Object { $_.Id }) -join ' ')"
  $oldId = $old[0].Id
  Stop-Process -Id $oldId -Force
  $killedAt = Get-Date
  $new = WaitFor { $d = @(Daemons) | Where-Object { $_.Id -ne $oldId } | Select-Object -First 1; if ($d) { $d } } 90
  Check 'W' 'the window starts a new daemon by itself' ($null -ne $new) "old $oldId, new $(if ($new) { $new.Id })"
  if ($null -eq $new) {
    Shot 'w-w4-no-new-daemon'
    Log 'the window did not start a daemon: closing and opening it'
    [void](CloseConsole)
    Start-Sleep -Seconds 3
    [void](StartConsole)
  }
  $back = WaitFor { $p = @(Panes); if ($p.Count -eq 4 -and @($p | Where-Object { $_.Header -match 'starting|reconnect|lost|ended' }).Count -eq 0) { $p } } 120
  Check 'W' 'the window shows the four notebooks again' ($null -ne $back) "$(@(Panes) | ForEach-Object { $_.Header }); $([int]((Get-Date) - $killedAt).TotalSeconds) s after the kill"
  Start-Sleep -Seconds 3
  Shot 'w-w5-after-daemon-restart'
  Verify 'daemon' $beforeKill
  Shot 'w-w6-daemon-checked'

  # --- the loop finishes: its output is complete
  $loopDone = WaitFor {
    $h = HeaderIn $loopPane ".\loop.ps1 $ticks"
    if ($h -and -not ($h.Label -match '(^|, )(running|queued)(,|$)')) { $h }
  } 600
  Check 'W' 'the test loop finishes all its ticks' ($null -ne $loopDone) "$(if ($loopDone) { $loopDone.Label })"
  $lines = TickLines
  $numbers = @($lines | ForEach-Object { if ($_ -match '^tick (\d+) ') { [int]$Matches[1] } })
  $inOrder = ($numbers.Count -eq $ticks) -and (($numbers -join ',') -eq ((1..$ticks) -join ','))
  Check 'W' "the loop's file holds ticks 1 to $ticks, each once, in order" $inOrder "$($numbers.Count) lines"
  $bad = @($lines | Where-Object { $_ -notmatch '^tick \d+ 200 pid=\d+ start=\S+ loop-pid=\d+ t=' })
  Check 'W' 'every tick was answered 200' ($bad.Count -eq 0) "$($bad | Select-Object -First 2)"
  $servers = @($lines | ForEach-Object { if ($_ -match 'pid=(\d+) start=(\S+)') { "$($Matches[1])/$($Matches[2])" } } | Sort-Object -Unique)
  Check 'W' 'every tick came from the same server process' ($servers.Count -eq 1) "$($servers -join ' ')"
  $loopPids = @($lines | ForEach-Object { if ($_ -match 'loop-pid=(\d+)') { $Matches[1] } } | Sort-Object -Unique)
  Check 'W' 'every tick ran in the same test-loop kernel process' ($loopPids.Count -eq 1) "$($loopPids -join ' ')"
  $stamps = @($lines | ForEach-Object { if ($_ -match ' t=(\d\d):(\d\d):(\d\d\.\d+)') { [double]$Matches[1] * 3600 + [double]$Matches[2] * 60 + [double]$Matches[3] } })
  $gap = 0.0
  for ($i = 1; $i -lt $stamps.Count; $i++) { $gap = [Math]::Max($gap, $stamps[$i] - $stamps[$i - 1]) }
  Check 'W' 'no gap between ticks above 6 seconds (two restarts inside)' ($gap -lt 6) "largest gap $([Math]::Round($gap, 2)) s"
  # The window's accessible text holds the rows it shows, not the whole output, and a finished
  # cell does not scroll to its end by itself: what is shown is logged, not judged. The whole
  # output is checked against the daemon's copy by workbench.rs.
  $outputText = if ($loopDone) { OutputIn $loopPane $loopDone.Cell } else { $null }
  Log "the finished cell's rows shown: $((([string]$outputText) -replace '\s+', ' ').Substring(0, [Math]::Min(120, ([string]$outputText).Length)))"
  Shot 'w-w7-loop-done'

  # --- the end: nvim and the server are ended by hand, then the window closes
  [void](FocusLive $notes)
  Keys '^o'
  TypeText ':q!'
  Keys '{ENTER}'
  $nvimEnded = WaitFor { $h = HeaderIn $notes 'nvim notes.md'; if ($h -and $h.Label -notmatch '(^|, )(running|queued)(,|$)') { $h } } 30
  Check 'W' 'nvim ends when told to; the notes are not written' (($null -ne $nvimEnded) -and -not (Test-Path (Join-Path $Repo 'notes.md'))) "$(if ($nvimEnded) { $nvimEnded.Label })"
  [void](FocusLive $apiPane)
  Keys '^c'
  $serverEnded = WaitFor { $h = HeaderIn $apiPane 'python server.py'; if ($h -and $h.Label -notmatch '(^|, )(running|queued)(,|$)') { $h } } 30
  Check 'W' 'Ctrl+C ends the server' ($null -ne $serverEnded) "$(if ($serverEnded) { $serverEnded.Label })"
  Shot 'w-w8-end'
  [void](CloseConsole)
  Finish 0
}

# ---- H: the huge output, in the window (spec §18 H, §10.3, M-08) -----------------------------------
# A cell that writes $FloodMb megabytes of 80-character lines (flood.py), with a Python prompt in
# a second notebook that is typed into before and during the flood. Afterwards: the cell is
# collapsed with head and tail, "earlier output removed" shows (when the flood exceeds the
# surface's 500 MB budget), and the find bar finds a line near the end. The daemon's and the
# window's working sets are sampled all along. This block ends the script.
if ($Scenario -eq 'H') {
  $lineBytes = 80
  $total = [int64]$FloodMb * 1000 * 1000
  $lineCount = [int64]($total / $lineBytes)
  $flood = @'
import sys
total = int(sys.argv[1]) * 1000 * 1000
lines = total // 80
needle_at = lines - 100
filler = "x" * 61
out = sys.stdout.buffer
n = 0
block = 4000
while n < lines:
    end = min(n + block, lines)
    parts = []
    for i in range(n, end):
        if i == needle_at:
            parts.append("needle-near-the-end %011d %s\n" % (i, "y" * 41))
        else:
            parts.append("flood %011d %s\n" % (i, filler))
    out.write("".join(parts).encode("ascii"))
    n = end
out.flush()
print("flood-done", lines)
'@
  [IO.File]::WriteAllText((Join-Path $Repo 'flood.py'), $flood)
  $pyScreenWaiting = '>>>'

  function ProcStat([string] $name) {
    $p = Get-Process -Name $name -ErrorAction SilentlyContinue | Sort-Object WorkingSet64 -Descending | Select-Object -First 1
    if ($p) { return [int64]$p.WorkingSet64 } else { return 0 }
  }
  # One key typed into the live cell of $pane and the time until its screen shows it (UI
  # Automation polling: a coarse figure, compared with itself, never with M-03's 20 ms).
  function EchoSample($screen, [string] $ch, [string] $expected) {
    $watch = [System.Diagnostics.Stopwatch]::StartNew()
    [System.Windows.Forms.SendKeys]::SendWait($ch)
    $deadline = 3000
    while ($watch.ElapsedMilliseconds -lt $deadline) {
      $v = $null
      try { $v = $screen.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value } catch { }
      if ($v -and $v.Contains($expected)) { return [double]$watch.Elapsed.TotalMilliseconds }
    }
    return [double]$deadline
  }
  function Percentile($values, [double] $p) {
    $sorted = @($values | Sort-Object)
    if ($sorted.Count -eq 0) { return 0 }
    $index = [Math]::Min($sorted.Count - 1, [int][Math]::Ceiling($p * $sorted.Count) - 1)
    return $sorted[[Math]::Max(0, $index)]
  }
  # The screen probe (latency.ps1's): keys through keybd_event, timed with the performance
  # counter, and copies of a small box of the composed desktop.
  Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
namespace M215 {
public static class Probe {
  [DllImport("kernel32.dll")] static extern bool QueryPerformanceCounter(out long c);
  [DllImport("kernel32.dll")] static extern bool QueryPerformanceFrequency(out long f);
  [DllImport("user32.dll")] static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
  static long freq; static int cw, ch;
  static System.Drawing.Bitmap gb; static System.Drawing.Graphics gg;
  public static void Open(int w, int h) {
    QueryPerformanceFrequency(out freq);
    gb = new System.Drawing.Bitmap(w, h, System.Drawing.Imaging.PixelFormat.Format32bppArgb);
    gg = System.Drawing.Graphics.FromImage(gb);
    cw = w; ch = h;
  }
  public static void Close() { gg.Dispose(); gb.Dispose(); }
  public static byte[] Grab(int x, int y) {
    gg.CopyFromScreen(x, y, 0, 0, new System.Drawing.Size(cw, ch));
    System.Drawing.Imaging.BitmapData bd = gb.LockBits(new System.Drawing.Rectangle(0, 0, cw, ch),
      System.Drawing.Imaging.ImageLockMode.ReadOnly, System.Drawing.Imaging.PixelFormat.Format32bppArgb);
    byte[] data = new byte[cw * ch * 4];
    Marshal.Copy(bd.Scan0, data, 0, data.Length);
    gb.UnlockBits(bd);
    return data;
  }
  public static int[] DiffBox(byte[] a, byte[] b, int w) {
    int n = 0, x0 = int.MaxValue, y0 = int.MaxValue, x1 = -1, y1 = -1;
    for (int i = 0; i < a.Length; i += 4) {
      if (a[i] != b[i] || a[i + 1] != b[i + 1] || a[i + 2] != b[i + 2]) {
        n++; int p = i / 4, x = p % w, y = p / w;
        if (x < x0) x0 = x; if (x > x1) x1 = x; if (y < y0) y0 = y; if (y > y1) y1 = y;
      }
    }
    return new int[] { n, x0, y0, x1, y1 };
  }
  public static int Diff(byte[] a, byte[] b) {
    int n = 0;
    for (int i = 0; i < a.Length; i += 4)
      if (a[i] != b[i] || a[i + 1] != b[i + 1] || a[i + 2] != b[i + 2]) n++;
    return n;
  }
  public static double Now() { long c; QueryPerformanceCounter(out c); return c * 1000.0 / freq; }
  public static void Key(byte vk) { keybd_event(vk, 0, 0u, UIntPtr.Zero); keybd_event(vk, 0, 2u, UIntPtr.Zero); }
  // Presses `vk`, then copies (x, y) until at least `need` pixels differ from `baseline`.
  // Milliseconds, or -1 after `timeout` ms.
  public static double Sample(byte vk, int x, int y, byte[] baseline, int need, double timeout) {
    double t0 = Now();
    Key(vk);
    while (true) {
      byte[] now = Grab(x, y);
      double t = Now();
      if (Diff(now, baseline) >= need) return t - t0;
      if (t - t0 > timeout) return -1;
    }
  }
  // Copies (x, y) until fewer than `need` pixels differ from `baseline` (the glyph is gone; a
  // blinking cursor changes fewer), at most `timeout` ms; whether they do.
  public static bool Settle(int x, int y, byte[] baseline, int need, double timeout) {
    double t0 = Now();
    while (Now() - t0 < timeout) {
      if (Diff(Grab(x, y), baseline) < need) return true;
      System.Threading.Thread.Sleep(5);
    }
    return false;
  }
}
}
'@
  if (-not (StartConsole)) { Log 'no window'; Finish 2 }
  $floodPane = WaitFor {
    $p = @(Panes)
    if ($p.Count -eq 1 -and $p[0].Header -match 'pwsh|powershell' -and $p[0].Header -notmatch 'starting|failed|ending|ended|lost') { $p[0].Id }
  } 180
  Check 'H' 'the default view shows one PowerShell notebook' ($null -ne $floodPane) "$(@(Panes) | ForEach-Object { $_.Header })"
  if ($null -eq $floodPane) { [void](CloseConsole); Finish 1 }
  [void](RunIn $floodPane "Set-Location '$Repo'")
  # A second notebook, with a Python prompt to type into.
  Keys '^+n'
  [void](WaitFor { ById 'console.dialog' } 10)
  [void](ChooseProfile 'PowerShell')
  $typePane = (WaitNewPane @($floodPane)).Id
  Check 'H' 'a second notebook opens beside it' ($null -ne $typePane)
  if ($null -eq $typePane) { Shot 'h-0-failed'; [void](CloseConsole); Finish 1 }
  [void](FocusEditor $typePane)
  TypeText 'python'
  Keys '{ENTER}'
  $prompt = WaitFor { $s = LiveOf $typePane; if ($s -and (ValueOf $s) -match '>>>') { $s } } 40
  Check 'H' 'the second notebook runs a Python prompt in a live cell' ($null -ne $prompt)
  if ($null -eq $prompt) { Shot 'h-0-failed'; [void](CloseConsole); Finish 1 }

  # Typing into the Python prompt, measured two ways (spec §1.5 M-03, M-08):
  # * the screen probe: the key is sent with keybd_event and the composed desktop is copied in a
  #   tight loop until the glyph shows (crates/console-ui/examples/m1_scenarios/latency.ps1's
  #   method); no UI Automation call is made while a sample is taken, so the window's own cost
  #   is measured;
  # * UI Automation polling of the live screen's text (the earlier method), whose calls load the
  #   window too: compared with itself only.
  function TypeSamples([int] $count, [int] $pauseMs) {
    $times = @()
    $screen = LiveOf $typePane
    ClickCenter $screen
    Front
    for ($i = 0; $i -lt $count; $i++) {
      $times += EchoSample $screen 'a' '>>> a'
      # Backspace takes the character away again; wait until the screen shows that.
      [System.Windows.Forms.SendKeys]::SendWait('{BACKSPACE}')
      $erase = [System.Diagnostics.Stopwatch]::StartNew()
      while ($erase.ElapsedMilliseconds -lt 2000) {
        $v = ValueOf $screen
        if ($v -and -not $v.Contains('>>> a')) { break }
      }
      Start-Sleep -Milliseconds $pauseMs
    }
    return $times
  }
  # Calibrates the screen probe on the Python prompt's live screen: types the key five times,
  # finds the box of pixels it changes, and returns where to copy and how many pixels must change.
  function ProbeSetup {
    $screen = LiveOf $typePane
    if ($null -eq $screen) { return $null }
    ClickCenter $screen
    Front
    $s = $screen.Current.BoundingRectangle
    $cx = [int]$s.X; $cy = [int]$s.Y
    $cw = [int][Math]::Min($s.Width, 400); $ch = [int][Math]::Min($s.Height, 120)
    [M215.Probe]::Open($cw, $ch)
    $counts = @(); $box = $null
    for ($i = 0; $i -lt 5; $i++) {
      $empty = [M215.Probe]::Grab($cx, $cy)
      [M215.Probe]::Key(0x4D)
      Start-Sleep -Milliseconds 500
      $with = [M215.Probe]::Grab($cx, $cy)
      $b = [M215.Probe]::DiffBox($with, $empty, $cw)
      $counts += $b[0]
      if ($b[0] -gt 0) {
        if ($null -eq $box) { $box = @($b[1], $b[2], $b[3], $b[4]) }
        else { $box = @([Math]::Min($box[0], $b[1]), [Math]::Min($box[1], $b[2]), [Math]::Max($box[2], $b[3]), [Math]::Max($box[3], $b[4])) }
      }
      [M215.Probe]::Key(0x08)
      Start-Sleep -Milliseconds 500
    }
    [M215.Probe]::Close()
    $glyph = ($counts | Sort-Object)[2]
    Log "probe calibration in ($cx, $cy, ${cw}x${ch}): the glyph changes $glyph pixels (counts $($counts -join ',')), box $($box -join ',')"
    if ($glyph -lt 16 -or $null -eq $box) { return $null }
    $px = [Math]::Max(0, $box[0] - 4); $py = [Math]::Max(0, $box[1] - 4)
    return [pscustomobject]@{
      x = $cx + $px; y = $cy + $py
      w = [Math]::Max(16, $box[2] - $box[0] + 9); h = [Math]::Max(16, $box[3] - $box[1] + 9)
      need = [Math]::Max(8, [int]($glyph / 2))
    }
  }
  # Probe samples: the key, the time to its glyph, Backspace, a pause. -1 counts as lost.
  function ProbeSamples($setup, [int] $count) {
    $ms = New-Object System.Collections.ArrayList
    $lost = 0
    [M215.Probe]::Open($setup.w, $setup.h)
    for ($i = 0; $i -lt $count; $i++) {
      $empty = [M215.Probe]::Grab($setup.x, $setup.y)
      $t = [M215.Probe]::Sample(0x4D, $setup.x, $setup.y, $empty, $setup.need, 2000)
      if ($t -lt 0) { $lost++ } else { [void]$ms.Add($t) }
      Start-Sleep -Milliseconds 120
      [M215.Probe]::Key(0x08)
      [void][M215.Probe]::Settle($setup.x, $setup.y, $empty, $setup.need, 1000)
      Start-Sleep -Milliseconds 150
    }
    [M215.Probe]::Close()
    return [pscustomobject]@{ ms = @($ms); lost = $lost }
  }
  function Summary($values) {
    if (@($values).Count -eq 0) { return 'no sample' }
    "p50 $([Math]::Round((Percentile $values 0.5), 1)) ms, p95 $([Math]::Round((Percentile $values 0.95), 1)) ms, max $([Math]::Round(($values | Measure-Object -Maximum).Maximum, 1)) ms, n=$(@($values).Count)"
  }

  $probe = ProbeSetup
  Check 'H' 'the screen probe finds the typed glyph on the live screen' ($null -ne $probe)
  $idleProbe = if ($probe) { ProbeSamples $probe 40 } else { $null }
  $idle = TypeSamples 20 150
  $idleP50 = Percentile $idle 0.5
  $idleP95 = Percentile $idle 0.95
  Check 'H' 'idle: typed characters in the Python prompt appear' ($idleP95 -lt 3000) "screen probe: $(if ($idleProbe) { Summary $idleProbe.ms }); UI Automation polling: $(Summary $idle)"

  # The flood.
  $baselineDaemon = ProcStat 'consoled'
  $baselineGui = ProcStat 'console-gui'
  [void](FocusEditor $floodPane)
  TypeText "python flood.py $FloodMb"
  $floodStart = Get-Date
  Keys '{ENTER}'
  $running = WaitFor { $h = HeaderIn $floodPane "python flood.py $FloodMb"; if ($h -and $h.Label -match '(^|, )running(,|$)') { $h } } 30
  Check 'H' "the flood ($FloodMb MB, $lineCount lines) runs in a cell" ($null -ne $running)
  $peakDaemon = $baselineDaemon; $peakGui = $baselineGui
  # A click on the other notebook's prompt while the flood's pane has the keyboard, then one
  # key: first thing, so that the flood (tens of seconds) is sure to be running. Reported as
  # KNOWN either way until package M3-19 makes it a check; "not run" when it could not be tried.
  $clickWhat = 'a click on the other notebook during the flood gives it the keyboard'
  $typeScreen = LiveOf $typePane
  $stillRunning = HeaderIn $floodPane "python flood.py $FloodMb"
  if (-not $probe) {
    Known 'H' $clickWhat $false 'not run: the screen probe found no glyph'
  } elseif (-not $typeScreen) {
    Known 'H' $clickWhat $false "not run: the Python prompt's live screen was not found"
  } elseif (-not ($stillRunning -and $stillRunning.Label -match '(^|, )running(,|$)')) {
    Known 'H' $clickWhat $false 'not run: the flood had ended before the click'
  } else {
    ClickCenter $typeScreen
    $clicked = ProbeSamples $probe 1
    if ($clicked.ms.Count -gt 0) {
      Known 'H' $clickWhat $true "the key's glyph showed in $([Math]::Round($clicked.ms[0], 1)) ms"
    } else {
      Known 'H' $clickWhat $false "the key's glyph did not show within 2 s; the window's root moves the focus back to the pane its workbench says is focused on every daemon message, before the frame that tells the workbench of the click (crates/console-ui/src/root.rs sync_focus)"
    }
  }
  # Then the screen probe alone (no UI Automation call while it samples), then the polling.
  # The keyboard goes to the Python prompt by the keyboard, whatever the click did: Alt+Right,
  # the pane to the right (spec §3.1); from the right-hand pane it stays there.
  Front
  Keys '%{RIGHT}'
  Start-Sleep -Milliseconds 300
  $busyProbe = if ($probe) { ProbeSamples $probe 40 } else { $null }
  $probeSeconds = ((Get-Date) - $floodStart).TotalSeconds
  $during = @()
  $shotTaken = $false
  $deadline = (Get-Date).AddSeconds(600)
  while ((Get-Date) -lt $deadline) {
    $h = HeaderIn $floodPane "python flood.py $FloodMb"
    if ($h -and -not ($h.Label -match '(^|, )(running|queued)(,|$)')) { break }
    $peakDaemon = [Math]::Max($peakDaemon, (ProcStat 'consoled'))
    $peakGui = [Math]::Max($peakGui, (ProcStat 'console-gui'))
    if ($during.Count -lt 20) {
      $during += TypeSamples 1 0
      if (-not $shotTaken -and $during.Count -ge 5) { Shot 'h-1-flood-running'; $shotTaken = $true }
    }
    Start-Sleep -Milliseconds 300
  }
  $floodSeconds = ((Get-Date) - $floodStart).TotalSeconds
  $done = HeaderIn $floodPane "python flood.py $FloodMb"
  Check 'H' 'the flood finishes and its cell succeeded' ($done -and $done.Label -match 'succeeded') "$(if ($done) { $done.Label }); $([Math]::Round($floodSeconds, 1)) s, $([Math]::Round($FloodMb / [Math]::Max($floodSeconds, 0.1), 1)) MB/s through the window"
  $peakDaemon = [Math]::Max($peakDaemon, (ProcStat 'consoled'))
  $peakGui = [Math]::Max($peakGui, (ProcStat 'console-gui'))
  Log "probe samples during the flood: $(if ($busyProbe) { $busyProbe.ms.Count }) in the first $([Math]::Round($probeSeconds, 1)) s; UI Automation samples: $($during.Count)"
  if ($busyProbe -and $idleProbe -and $busyProbe.ms.Count -ge 10 -and $idleProbe.ms.Count -ge 10) {
    $idleP95Probe = Percentile $idleProbe.ms 0.95
    $busyP95Probe = Percentile $busyProbe.ms 0.95
    Check 'H' 'typing in the other notebook during the flood: p95 within twice the idle p95 (M-08, screen probe)' ($busyP95Probe -le 2 * $idleP95Probe) "during: $(Summary $busyProbe.ms), $($busyProbe.lost) lost; idle: $(Summary $idleProbe.ms), $($idleProbe.lost) lost; ratio $([Math]::Round($busyP95Probe / [Math]::Max($idleP95Probe, 0.1), 2))"
  } else {
    Check 'H' 'typing in the other notebook during the flood was sampled with the screen probe' $false "idle $(if ($idleProbe) { $idleProbe.ms.Count }), during $(if ($busyProbe) { $busyProbe.ms.Count }) samples"
  }
  if ($during.Count -ge 5) {
    Log "typing during the flood, UI Automation polling (its calls load the window): during $(Summary $during); idle $(Summary $idle)"
  }
  $daemonGrowth = [int](($peakDaemon - $baselineDaemon) / 1MB)
  Check 'H' 'the daemon stays within its memory model (peak working set grew by less than 128 MiB)' ($daemonGrowth -lt 128) "daemon $([int]($baselineDaemon / 1MB)) -> peak $([int]($peakDaemon / 1MB)) MiB; window $([int]($baselineGui / 1MB)) -> peak $([int]($peakGui / 1MB)) MiB"
  Shot 'h-2-flood-done'

  # The finished cell follows the end: its last line is shown.
  $cell = if ($done) { $done.Cell }
  function OutputText {
    $parts = @()
    if ($cell) {
      foreach ($element in (Matching (PaneById $floodPane).Element "^console\.cell\.$cell\.output\.\d+$")) { $parts += (ValueOf $element) }
    }
    return ($parts -join "`n")
  }
  $tail = WaitFor { $t = OutputText; if ($t -match 'flood-done') { $t } } 20
  Check 'H' 'the finished cell shows its end: the last line is there' ($null -ne $tail) "$(if ($tail) { $tail.Length } else { 0 }) characters of output text"

  # Ctrl+Home: the start of the cell, with its collapsed head and the notices (spec §3.4, §10.3).
  [void](FocusEditor $floodPane)
  Keys '^{HOME}'
  # The head's lines are fetched once they are in the window.
  $text = WaitFor { $t = OutputText; if ($t -match '(?m)^flood \d{11} ') { $t } } 15
  if ($null -eq $text) { $text = OutputText }
  if ($FloodMb -gt 500) {
    Check 'H' 'Ctrl+Home: the cell shows "earlier output removed" above its head (surface budget)' ($text -match 'earlier output removed') "$($text.Length) characters of output text"
  } else {
    Log "flood of $FloodMb MB is under the surface budget (500 MB): no earlier output removed is expected"
  }
  $head = @(($text -split "`n") | Where-Object { $_ -match '^flood \d{11} ' } | Select-Object -First 1)
  Check 'H' 'Ctrl+Home: and its head, the first kept lines' ($head.Count -eq 1) "$(if ($head.Count) { ([string]$head[0]).Substring(0, [Math]::Min(60, ([string]$head[0]).Length)) })"
  # The row that says how many lines are hidden follows the head, which in a narrow pane is
  # taller than the pane (each line wraps): down the head with the wheel over the pane, five
  # notches at a time, at most 25 times (some 375 rows), until the row is there.
  $collapsedOf = { if ($cell) { Within (PaneById $floodPane).Element "console.cell.$cell.collapsed" } }
  $collapsed = WaitFor { & $collapsedOf } 5
  $notches = 0
  for ($round = 0; $null -eq $collapsed -and $cell -and $round -lt 25; $round++) {
    $p = (PaneById $floodPane).Element.Current.BoundingRectangle
    [void][M203.Native]::SetCursorPos([int]($p.X + $p.Width / 2), [int]($p.Y + $p.Height / 2))
    for ($i = 0; $i -lt 5; $i++) { [M203.Native]::mouse_event(0x0800, 0, 0, [uint32]4294967176, [System.UIntPtr]::Zero); Start-Sleep -Milliseconds 100 }
    $notches += 5
    $collapsed = WaitFor { & $collapsedOf } 2
  }
  Check 'H' 'and below the head, the collapsed cell says how many lines are hidden' ($null -ne $collapsed) "$(if ($collapsed) { $collapsed.Current.Name }); $notches notches of the wheel"
  Shot 'h-3-collapsed'

  # Ctrl+End: the end of the cell again, where the pane follows output.
  Keys '^{END}'
  $end = WaitFor { $t = OutputText; if ($t -match 'flood-done') { $t } } 10
  Check 'H' 'Ctrl+End: the end of the cell again' ($null -ne $end)

  # Search from the end finds a line near the end, in output the window never loaded.
  Keys '^f'
  $field = WaitFor { Within (Within (PaneById $floodPane).Element 'console.pane.find') 'console.input-editor' } 10
  Check 'H' 'Ctrl+F opens the find bar' ($null -ne $field)
  $searchStart = Get-Date
  TypeText 'needle-near-the-end'
  $status = WaitFor {
    $s = Within (PaneById $floodPane).Element 'console.pane.find.status'
    if ($s -and $s.Current.Name -match '^1 of 1( so far)?(, paused)?:?') { $s.Current.Name }
  } 120
  $searchSeconds = ((Get-Date) - $searchStart).TotalSeconds
  Check 'H' 'search finds the line near the end' ($null -ne $status) "$(if ($status) { $status } else { (Within (PaneById $floodPane).Element 'console.pane.find.status').Current.Name }); $([Math]::Round($searchSeconds, 1)) s after the text was typed"
  Start-Sleep -Seconds 2
  $shown = ''
  foreach ($element in (Matching (PaneById $floodPane).Element "^console\.cell\.$cell\.output\.\d+$")) { $shown += (ValueOf $element) + "`n" }
  Check 'H' 'and the cell shows the line' ($shown -match 'needle-near-the-end') "$($shown.Length) characters"
  Shot 'h-4-search'
  Keys '{ESC}'

  # End.
  [void](FocusEditor $typePane)
  [void](WaitFor { $s = LiveOf $typePane; $s } 5)
  $screen = LiveOf $typePane
  if ($screen) { ClickCenter $screen }
  TypeText 'exit()'
  Keys '{ENTER}'
  [void](CloseConsole)
  Finish 0
}

# ---- S: Spike S in the window (spec §1.5 M-06, §19.2) ---------------------------------------------
# The notebooks tests/scale.rs wrote into the store before the daemon started: for each, its view
# from the sidebar, the wheel up from the end (200 notches, one every 25 ms), "Go to the start of
# the notebook", the wheel down from there, and the screen probe. Each part's start and end (ms
# since the Unix epoch) go to phases.txt; tests/scale.rs reads the window's frame log for them.
# This block ends the script.
if ($Scenario -eq 'S') {
  Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
namespace M317 {
public static class Wheel {
  [DllImport("kernel32.dll")] static extern bool QueryPerformanceCounter(out long c);
  [DllImport("kernel32.dll")] static extern bool QueryPerformanceFrequency(out long f);
  [DllImport("user32.dll")] static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
  static double Now() { long c, f; QueryPerformanceCounter(out c); QueryPerformanceFrequency(out f); return c * 1000.0 / f; }
  // One notch: 120 up, -120 down.
  public static void Notch(bool down) { mouse_event(0x0800, 0, 0, down ? unchecked((uint)-120) : 120u, UIntPtr.Zero); }
  // `count` notches at (x, y), one every `everyMs`.
  public static void Burst(int x, int y, bool down, int count, int everyMs) {
    SetCursorPos(x, y);
    double next = Now();
    for (int i = 0; i < count; i++) {
      Notch(down);
      next += everyMs;
      while (Now() < next) { System.Threading.Thread.Sleep(1); }
    }
  }
  static byte[] Grab(int x, int y, int w, int h) {
    using (var b = new System.Drawing.Bitmap(w, h, System.Drawing.Imaging.PixelFormat.Format32bppArgb))
    using (var g = System.Drawing.Graphics.FromImage(b)) {
      g.CopyFromScreen(x, y, 0, 0, new System.Drawing.Size(w, h));
      var d = b.LockBits(new System.Drawing.Rectangle(0, 0, w, h), System.Drawing.Imaging.ImageLockMode.ReadOnly, System.Drawing.Imaging.PixelFormat.Format32bppArgb);
      byte[] data = new byte[w * h * 4];
      Marshal.Copy(d.Scan0, data, 0, data.Length);
      b.UnlockBits(d);
      return data;
    }
  }
  // One notch down at (x, y), and the ms until a box around it shows other pixels; -1 after
  // `timeout` ms.
  public static double Probe(int x, int y, int w, int h, double timeout) {
    SetCursorPos(x, y);
    byte[] before = Grab(x - w / 2, y - h / 2, w, h);
    double t0 = Now();
    Notch(true);
    while (Now() - t0 < timeout) {
      byte[] now = Grab(x - w / 2, y - h / 2, w, h);
      for (int i = 0; i < now.Length; i += 4) {
        if (now[i] != before[i] || now[i + 1] != before[i + 1] || now[i + 2] != before[i + 2]) return Now() - t0;
      }
    }
    return -1;
  }
}
}
'@
  $phases = Join-Path $Out 'phases.txt'
  function NowMs { return [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }
  function Phase([string] $name, [int64] $from, [int64] $to) { Add-Content -Path $phases -Value "$name`t$from`t$to" }
  function AnyOutputHas([string] $text) {
    foreach ($element in (Matching $script:win '^console\.cell\..*\.output\.\d+$')) {
      $v = ValueOf $element
      if ($v -and $v.Contains($text)) { return $true }
    }
    return $false
  }
  function LineText([int] $cell, [int] $line) {
    $text = 'cell {0:D5} line {1:D4} ' -f $cell, $line
    $filler = 'abcdefghijklmnopqrstuvwxyz0123456789'
    while ($text.Length -lt 79) { $text += $filler.Substring(0, [Math]::Min($filler.Length, 79 - $text.Length)) }
    return $text
  }
  if (-not (StartConsole)) { Log 'no window'; Finish 2 }
  $start = Get-Process -Id $script:proc.Id
  Log "the window's working set at the start: $([int]($start.WorkingSet64 / 1MB)) MiB"
  foreach ($entry in ($ScaleViews -split ',')) {
    $view, $name, $lastCell = $entry -split '='
    [void](ClickId "console.sidebar.view.$view" 30)
    $pane = WaitFor { Panes | Where-Object { $_.Header -match [regex]::Escape($name) } | Select-Object -First 1 } 60
    Check 'S' "${name}: its view shows its notebook" ($null -ne $pane) "$(@(Panes) | ForEach-Object { $_.Header })"
    if ($null -eq $pane) { continue }
    $last = LineText ([int]$lastCell) 99
    $atEnd = WaitFor { AnyOutputHas $last } 60
    Check 'S' "${name}: the pane opens at the end, its last line shown" ($null -ne $atEnd)
    $r = $pane.Rect
    $cx = [int]($r.X + $r.Width / 2); $cy = [int]($r.Y + $r.Height / 2)

    $from = NowMs
    [M317.Wheel]::Burst($cx, $cy, $false, 200, 25)
    Phase "${name}: the wheel up from the end" $from (NowMs)
    Start-Sleep -Milliseconds 500

    $first = LineText 0 0
    $watch = [System.Diagnostics.Stopwatch]::StartNew()
    $from = NowMs
    Front
    Keys '^+p'
    [void](WaitFor { ById 'console.palette' } 10)
    TypeText 'Go to the start of the notebook'
    Start-Sleep -Milliseconds 300
    Keys '{ENTER}'
    $atStart = WaitFor { AnyOutputHas $first } 30
    Phase "${name}: to the start" $from (NowMs)
    Check 'S' "${name}: `"Go to the start of the notebook`" shows its first cell's output" ($null -ne $atStart) "$([Math]::Round($watch.Elapsed.TotalSeconds, 2)) s after the command, UI Automation polling included"
    Start-Sleep -Milliseconds 500

    $from = NowMs
    [M317.Wheel]::Burst($cx, $cy, $true, 200, 25)
    Phase "${name}: the wheel down from the start" $from (NowMs)
    Start-Sleep -Milliseconds 500

    $samples = @(); $lost = 0
    for ($i = 0; $i -lt 20; $i++) {
      $t = [M317.Wheel]::Probe($cx, $cy, 400, 120, 2000)
      if ($t -ge 0) { $samples += $t } else { $lost++ }
      Start-Sleep -Milliseconds 250
    }
    $sorted = @($samples | Sort-Object)
    if ($sorted.Count -gt 0) {
      $p50 = $sorted[[Math]::Max(0, [int][Math]::Ceiling(0.5 * $sorted.Count) - 1)]
      $p95 = $sorted[[Math]::Max(0, [int][Math]::Ceiling(0.95 * $sorted.Count) - 1)]
      Log ("{0}: screen probe, one notch to the pane's pixels changing: p50 {1:N1} ms, p95 {2:N1} ms, max {3:N1} ms (n {4}); {5} lost" -f $name, $p50, $p95, $sorted[-1], $sorted.Count, $lost)
    } else {
      Log "${name}: screen probe: no notch changed the pane's pixels within 2 s ($lost lost)"
    }
    $script:proc.Refresh()
    Log "${name}: the window's working set $([int]($script:proc.WorkingSet64 / 1MB)) MiB, peak $([int]($script:proc.PeakWorkingSet64 / 1MB)) MiB"
    Shot ("s-" + ($name -replace ' ', '-').ToLower())
  }
  [void](CloseConsole)
  Finish 0
}

# ---- B: iterate, and notes (spec §3.6, §3.7, §18 Scenario B, F-024, F-025, F-027) ------------------
# A fixture crate with a failing test. `cargo test` fails in a cell; the cell is edited in place to
# `cargo test parser` and run again (F2, Enter): the same cell shows the new run with a higher
# execution number; "1 earlier run" opens the run history, and one click on the earlier run shows
# it with its full output; Alt+Shift+C compares the two runs side by side and as a diff. Then the
# notes: Alt+Shift+B inserts a Markdown cell that is edited at once and rendered (a heading, a
# link named by its target, HTML shown as text, an image as its alt text), F2 edits it again,
# Ctrl+Shift+PageUp moves it above the command, Alt+Shift+A inserts another above it. This block
# ends the script.
if ($Scenario -eq 'B') {
  $fixture = Join-Path $Repo 'fixture'
  New-Item -ItemType Directory -Force -Path (Join-Path $fixture 'src') | Out-Null
  $manifest = "[package]`nname = `"fixture`"`nversion = `"0.1.0`"`nedition = `"2021`"`n`n[workspace]`n"
  [IO.File]::WriteAllText((Join-Path $fixture 'Cargo.toml'), $manifest)
  $lib = @'
/// Reads a number.
pub fn parse(text: &str) -> Option<u32> {
    text.trim().parse().ok()
}

/// Adds two numbers.
pub fn add(a: u32, b: u32) -> u32 {
    a + b
}

#[cfg(test)]
mod tests {
    #[test]
    fn parser_reads_a_number() {
        assert_eq!(super::parse(" 42 "), Some(42));
    }

    #[test]
    fn parser_refuses_words() {
        assert_eq!(super::parse("x"), None);
    }

    #[test]
    fn adds() {
        assert_eq!(super::add(2, 2), 5, "a test that fails on purpose");
    }
}
'@
  [IO.File]::WriteAllText((Join-Path $fixture 'src\lib.rs'), $lib)

  # The text a UI Automation node gives: its value, else its name.
  function TextOf($element) {
    if ($null -eq $element) { return '' }
    $value = ValueOf $element
    if ($value) { return $value } else { return $element.Current.Name }
  }
  function NumberOf($header) {
    if ($header -and $header.Label -match '^run (\d+),') { return [int]$Matches[1] } else { return -1 }
  }
  function HeaderOf([string] $pane, [string] $cell) {
    return HeadersIn $pane | Where-Object { $_.Cell -eq $cell } | Select-Object -First 1
  }
  # The Markdown cells of a pane: cell ID, name, and where they are.
  function NotesIn([string] $pane) {
    $p = PaneById $pane
    if ($null -eq $p) { return @() }
    $found = @()
    foreach ($element in (Matching $p.Element '^console\.cell\.([0-9a-f-]+)\.markdown$')) {
      [void]($element.Current.AutomationId -match '^console\.cell\.([0-9a-f-]+)\.markdown$')
      $found += [pscustomobject]@{ Cell = $Matches[1]; Name = $element.Current.Name; Top = $element.Current.BoundingRectangle.Y }
    }
    return $found
  }

  if (-not (StartConsole)) { Log 'no window'; Finish 2 }
  $pane = WaitFor {
    $p = @(Panes)
    if ($p.Count -eq 1 -and $p[0].Header -match 'pwsh|powershell' -and $p[0].Header -notmatch 'starting|failed|ending|ended|lost') { $p[0].Id }
  } 180
  Check 'B' 'the default view shows one PowerShell notebook' ($null -ne $pane) "$(@(Panes) | ForEach-Object { $_.Header })"
  if ($null -eq $pane) { [void](CloseConsole); Finish 1 }

  # The kernel finds the builder's toolchain, and works in the fixture.
  $toolchain = @()
  if ($RustupHome) { $toolchain += "`$env:RUSTUP_HOME = '$RustupHome'" }
  if ($CargoHome) { $toolchain += "`$env:Path = '$CargoHome\bin;' + `$env:Path" }
  if ($toolchain.Count -gt 0) {
    $found = RunIn $pane ($toolchain -join '; ')
    Check 'B' "the notebook's kernel is given the builder's toolchain" ($found -and $found.Label -match 'succeeded') "$(if ($found) { $found.Label })"
  }
  $ready = RunIn $pane "Set-Location '$fixture'"
  Check 'B' 'the notebook works in the fixture crate' ($ready -and $ready.Label -match 'succeeded') "$(if ($ready) { $ready.Label })"

  # 1. `cargo test` fails.
  $failed = RunIn $pane 'cargo test' 600
  Check 'B' 'cargo test fails: one test fails on purpose' ($failed -and $failed.Label -match 'failed, exit code 101') "$(if ($failed) { $failed.Label })"
  if ($null -eq $failed) { Shot 'b-0-failed'; [void](CloseConsole); Finish 1 }
  $cell = $failed.Cell
  $first = NumberOf $failed

  # 2. Edited in place to `cargo test parser` and run in the same cell, by keyboard: Ctrl+Up from
  # the input editor gives the last cell the keyboard (and scrolls to it), F2, the text, Enter.
  [void](FocusEditor $pane)
  Keys '^{UP}'
  $current = WaitFor { $h = ById "console.cell.$cell.header"; if ($h -and $h.Current.HasKeyboardFocus) { $h } } 10
  Check 'B' 'Ctrl+Up gives the cell the keyboard' ($null -ne $current)
  Keys '{F2}'
  $editor = WaitFor { ById "console.cell.$cell.editor" } 10
  Check 'B' "F2 opens the cell's editor in place" ($null -ne $editor)
  Keys '{END}'
  TypeText ' parser'
  Keys '{ENTER}'
  $rerun = WaitFor {
    $h = HeaderOf $pane $cell
    if ($h -and $h.Label.Contains('command: "cargo test parser"') -and -not ($h.Label -match '(^|, )(running|queued)(,|$)')) { $h }
  } 600
  Check 'B' 'the same cell shows the new run, and it succeeded' ($rerun -and $rerun.Label -match '(^|, )succeeded(,|$)') "$(if ($rerun) { $rerun.Label })"
  $second = NumberOf $rerun
  Check 'B' 'with a higher execution number' ($second -gt $first -and $first -gt 0) "[$first] then [$second]"
  Check 'B' 'the earlier run is kept: "1 earlier run"' ($rerun -and $rerun.Label.Contains('1 earlier run')) "$(if ($rerun) { $rerun.Label })"
  $cargoCells = @(HeadersIn $pane | Where-Object { $_.Label -match 'command: "cargo test' })
  Check 'B' 'no new cell: the run was in place' ($cargoCells.Count -eq 1) "$($cargoCells.Count) cargo cells"

  # 3. The run history (Ctrl+Up to the cell, Ctrl+Shift+H, or a click on "1 earlier run"); one
  # click on a run shows it with its output.
  Check 'B' '"1 earlier run" is a button that opens the run history' ($null -ne (ById "console.cell.$cell.action.history"))
  [void](FocusEditor $pane)
  Keys '^{UP}'
  [void](WaitFor { $h = ById "console.cell.$cell.header"; if ($h -and $h.Current.HasKeyboardFocus) { $h } } 10)
  Keys '^+h'
  $rows = WaitFor {
    $r = @(Matching (PaneById $pane).Element "^console\.cell\.$cell\.run\.[0-9a-f-]+$")
    if ($r.Count -ge 2) { $r }
  } 10
  $rowNames = @($rows | ForEach-Object { $_.Current.Name })
  Check 'B' 'the run history lists both runs, latest first, with number, status, duration and time' (
    $rows.Count -eq 2 -and $rowNames[0] -match "^run $second, succeeded, .*started .*latest" -and $rowNames[1] -match "^run $first, failed, exit code 101, .*started "
  ) ($rowNames -join ' | ')
  if ($rows.Count -ge 2) { ClickCenter $rows[1] }
  $earlier = WaitFor { $h = HeaderOf $pane $cell; if ($h -and $h.Label.Contains('showing run 1 of 2')) { $h } } 10
  Check 'B' 'one click shows the earlier run in the cell, with the text it ran' ($earlier -and $earlier.Label -match "^run $first, failed" -and $earlier.Label.EndsWith('command: "cargo test"')) "$(if ($earlier) { $earlier.Label })"
  $output = WaitFor { $t = OutputIn $pane $cell; if ($t -and $t -match 'test result: FAILED') { $t } } 30
  Check 'B' "the earlier run's whole output is there: the failing test and the result" ($output -and $output -match 'tests::adds' -and $output -match 'test result: FAILED') "$(if ($output) { $output.Length } else { 0 }) characters"
  Shot 'b-1-history'

  # 4. The two runs compared: side by side, then as a diff.
  Keys '%+c'
  $summary = WaitFor { $s = ById 'console.pane.compare.summary'; if ($s -and (TextOf $s) -match 'only in') { TextOf $s } } 30
  Check 'B' 'Alt+Shift+C compares the earlier run with the later one' ($null -ne $summary) "$summary"
  $old = TextOf (ById 'console.pane.compare.old')
  $new = TextOf (ById 'console.pane.compare.new')
  Check 'B' 'side by side: the failing run beside the passing one' ($old -match 'FAILED' -and $new -match 'test result: ok') "left: $($old.Length) characters, right: $($new.Length)"
  Shot 'b-2-compare'
  [void](ClickId 'console.pane.compare.unified')
  $diff = WaitFor { $d = ById 'console.pane.compare.diff'; if ($d) { $t = TextOf $d; if ($t -match '(^|\n)- ' -and $t -match '(^|\n)\+ ') { $t } } } 10
  Check 'B' 'and as a diff: removed and added lines marked' ($null -ne $diff) "$(if ($diff) { $diff.Length } else { 0 }) characters"
  Shot 'b-3-diff'
  Keys '{ESC}'
  Check 'B' 'Escape closes the comparison' ([bool](WaitFor { $null -eq (ById 'console.pane.compare') } 10))

  # 5. Notes: inserted from the input editor, edited at once, rendered.
  [void](FocusEditor $pane)
  Keys '%+b'
  $noteEditor = WaitFor { Matching (PaneById $pane).Element '^console\.cell\.[0-9a-f-]+\.editor$' | Select-Object -First 1 } 10
  Check 'B' 'Alt+Shift+B inserts a note and opens its editor' ($null -ne $noteEditor)
  TypeText '# Deploy notes'
  Keys '+{ENTER}'
  TypeText 'Run **after** the [docs](https://example.com) and <b>raw</b> ![a cat](https://example.com/cat.png)'
  Keys '{ENTER}'
  $note = WaitFor { NotesIn $pane | Where-Object { $_.Name -eq 'note: Deploy notes' } | Select-Object -First 1 } 10
  Check 'B' 'the note is rendered: named by its heading' ($null -ne $note) "$(@(NotesIn $pane | ForEach-Object { $_.Name }) -join ' | ')"
  if ($note) {
    $heading = ById "console.cell.$($note.Cell).markdown.0"
    Check 'B' 'its first row is the heading' ($heading -and $heading.Current.Name -eq 'Deploy notes') "$(if ($heading) { $heading.Current.ControlType.ProgrammaticName + ' ' + $heading.Current.Name })"
    $rowsText = @(Matching (PaneById $pane).Element "^console\.cell\.$($note.Cell)\.markdown\.\d+$" | ForEach-Object { TextOf $_ }) -join "`n"
    Check 'B' 'raw HTML is text, the image is its alt text, nothing is loaded' ($rowsText.Contains('<b>raw</b>') -and $rowsText.Contains('[image: a cat]') -and -not $rowsText.Contains('cat.png')) $rowsText
    $link = Matching (PaneById $pane).Element "^console\.cell\.$($note.Cell)\.link\." | Select-Object -First 1
    Check 'B' 'the link is a link named by its text' ($link -and $link.Current.Name -eq 'docs' -and $link.Current.ControlType.ProgrammaticName -match 'Hyperlink') "$(if ($link) { $link.Current.ControlType.ProgrammaticName + ' ' + $link.Current.Name })"
  }
  Shot 'b-4-markdown'

  # F2 edits the note again (it has the keyboard): a line more.
  Keys '{F2}'
  [void](WaitFor { Matching (PaneById $pane).Element '^console\.cell\.[0-9a-f-]+\.editor$' | Select-Object -First 1 } 10)
  Keys '^{END}'
  Keys '+{ENTER}'
  TypeText 'Edited in place.'
  Keys '{ENTER}'
  $edited = WaitFor {
    if ($note) {
      $t = @(Matching (PaneById $pane).Element "^console\.cell\.$($note.Cell)\.markdown\.\d+$" | ForEach-Object { TextOf $_ }) -join "`n"
      if ($t.Contains('Edited in place.')) { $t }
    }
  } 10
  Check 'B' 'F2 edits the note in place' ($null -ne $edited)

  # Ctrl+Shift+PageUp moves it above the command; Alt+Shift+A inserts a note above it.
  Keys '^+{PGUP}'
  $moved = WaitFor {
    $n = NotesIn $pane | Where-Object { $_.Name -eq 'note: Deploy notes' } | Select-Object -First 1
    $h = ById "console.cell.$cell.header"
    if ($n -and $h -and $n.Top -lt $h.Current.BoundingRectangle.Y) { $n }
  } 10
  Check 'B' 'Ctrl+Shift+PageUp moves the note above the command' ($null -ne $moved)
  Keys '%+a'
  [void](WaitFor { Matching (PaneById $pane).Element '^console\.cell\.[0-9a-f-]+\.editor$' | Select-Object -First 1 } 10)
  TypeText 'Top note'
  Keys '{ENTER}'
  $order = WaitFor {
    $notes = @(NotesIn $pane | Sort-Object Top)
    if ($notes.Count -ge 2 -and $notes[0].Name -eq 'note: Top note' -and $notes[1].Name -eq 'note: Deploy notes') { $notes }
  } 10
  Check 'B' 'Alt+Shift+A inserts a note above it' ($null -ne $order) "$(@(NotesIn $pane | Sort-Object Top | ForEach-Object { $_.Name }) -join ' | ')"
  Shot 'b-5-notes-moved'

  [void](CloseConsole)
  Finish 0
}

# ---- the first window ------------------------------------------------------------------------------
if (-not (StartConsole)) { Log 'no window'; Finish 2 }
Log "window of process $($script:proc.Id)"
$first = WaitFor {
  $p = @(Panes)
  if ($p.Count -eq 1 -and $p[0].Header -match 'pwsh|powershell' -and $p[0].Header -notmatch 'starting|failed|ending|ended|lost') { $p[0] }
} 180
Check 'S' 'the default view shows one PowerShell notebook' ($null -ne $first) "$(@(Panes) | ForEach-Object { $_.Header })"
if ($null -eq $first) { [void](CloseConsole); Finish 1 }
$pwsh = $first.Id
Check 'S' 'a one-pane view shows no split UI' (($null -eq (ById "console.pane.$pwsh.close")) -and @(Matching $script:win '^console\.split\.').Count -eq 0)
$main = ViewIdNamed 'Main'
Check 'S' 'the sidebar lists the workspace and its view' (($null -ne $main) -and ($null -ne (Matching $script:win '^console\.sidebar\.workspace\.')))
Shot 'w-0-open'

# ---- S: two notebooks side by side ----------------------------------------------------------------
[void](WaitFor { EditorFocusedIn $pwsh } 15)
$cd = RunIn $pwsh "Set-Location '$Repo'"
Check 'S' 'PowerShell runs a command' ($cd -and $cd.Label -match 'succeeded') "$($cd.Label)"
Keys '^+n'
$dialog = WaitFor { ById 'console.dialog' } 10
Check 'S' 'Ctrl+Shift+N asks for the profile' ($null -ne $dialog)
$bashButton = WaitFor {
  Matching $script:win '^console\.dialog\.profile\.' | Where-Object { $_.Current.Name -eq 'Git Bash' } | Select-Object -First 1
} 10
Check 'S' 'Git Bash is offered' ($null -ne $bashButton) "$(@(Matching $script:win '^console\.dialog\.profile\.') | ForEach-Object { $_.Current.Name })"
if ($bashButton) { ClickCenter $bashButton }
$two = WaitFor {
  $p = @(Panes)
  if ($p.Count -eq 2 -and $p[1].Header -match 'bash' -and $p[1].Header -notmatch 'starting') { $p }
} 120
Check 'S' 'a Git Bash notebook opens to the right' ($null -ne $two) "$(@(Panes) | ForEach-Object { $_.Header })"
if ($null -eq $two) { Shot 'w-1-failed'; [void](CloseConsole); Finish 1 }
$bash = $two[1].Id
Check 'S' 'the two panes are side by side' ($two[1].Rect.X -ge ($two[0].Rect.X + $two[0].Rect.Width - 2)) "$($two[0].Rect) | $($two[1].Rect)"
Check 'S' 'the new notebook has the focus' ([bool](WaitFor { EditorFocusedIn $bash } 15))
$echo = RunIn $bash 'echo hello-from-bash'
$echoed = if ($echo) { WaitFor { $o = OutputIn $bash $echo.Cell; if ($o -match 'hello-from-bash') { $o } } 15 }
Check 'S' 'Git Bash runs a command' ($null -ne $echoed) "$($echo.Label)"
Keys '%{LEFT}'
Check 'S' 'Alt+Left moves the focus to PowerShell' ([bool](WaitFor { EditorFocusedIn $pwsh } 10))
$major = RunIn $pwsh '$PSVersionTable.PSVersion.Major'
$seven = if ($major) { WaitFor { $o = OutputIn $pwsh $major.Cell; if ($o -match '7') { $o } } 15 }
Check 'S' 'PowerShell runs a command beside it' ($null -ne $seven) "$($major.Label)"
Keys '%{RIGHT}'
Check 'S' 'Alt+Right moves the focus back' ([bool](WaitFor { EditorFocusedIn $bash } 10))
Shot 'w-1-side-by-side'

# ---- C: a program's clipboard write (OSC 52), asked once per kernel session -----------------------
# The builder's clipboard only: this script never runs on a developer's PC.
# The question is a bar over the bottom of its notebook's pane that never takes the focus, not
# even on a click (spec §12.2): keys typed while it shows go where they went. F6 / Shift+F6
# reach it on purpose; then Enter or Escape denies and Alt+A allows. A click on Allow counts
# only once the bar stood still for its grace time (here $ClipboardGrace, see StartConsole).
function ClipboardText {
  try { return ([string](Get-Clipboard -Raw)).TrimEnd("`r", "`n") } catch { return "(unreadable: $_)" }
}
function QuestionPart([string] $part) {
  $element = ById "console.clipboard-question.$part"
  if ($element) { return $element.Current.Name } else { return '' }
}
function QuestionFocused {
  $bar = ById 'console.clipboard-question'
  return ($null -ne $bar) -and $bar.Current.HasKeyboardFocus
}
# Moves the focus region by region (Shift+F6) until a question has it, then waits out the
# question's grace time.
function FocusQuestion {
  for ($i = 0; $i -lt 6 -and -not (QuestionFocused); $i++) {
    Keys '+{F6}'
    Start-Sleep -Milliseconds 300
  }
  $focused = [bool](QuestionFocused)
  Start-Sleep -Milliseconds ($ClipboardGrace + 500)
  return $focused
}
Set-Clipboard -Value 'ck-sentinel'
$pwshWrite = @'
[Console]::Out.Write([char]27 + ']52;c;' + [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes('ck-clip-deny')) + [char]7)
'@
Keys '%{LEFT}'
[void](WaitFor { EditorFocusedIn $pwsh } 10)
TypeText $pwshWrite
Keys '{ENTER}'
$asked = WaitFor { if ((QuestionPart 'text') -match 'ck-clip-deny') { ById 'console.clipboard-question' } } 30
Check 'C' 'a PowerShell write asks first, in a bar showing its text' ($null -ne $asked) "$(QuestionPart 'headline') | $(QuestionPart 'text')"
Check 'C' 'the bar names the notebook and never calls the command the asker' ((QuestionPart 'headline') -match '^A program in ') "$(QuestionPart 'headline')"
$allow = ById 'console.clipboard-question.allow'
Check 'C' 'Deny and "Allow once for this kernel session (Alt+A)" are offered' (($null -ne (ById 'console.clipboard-question.deny')) -and $allow -and $allow.Current.Name -match '^Allow once for this kernel session')
Check 'C' 'the bar takes no focus: the editor keeps it' ([bool](EditorFocusedIn $pwsh))
Check 'C' 'nothing is written before the answer' ((ClipboardText) -eq 'ck-sentinel') "$(ClipboardText)"
Shot 'c-1-asked'
# Type-ahead: Alt+A and a command with Enter, typed while the bar shows, go to the editor.
Keys '%a'
TypeText 'echo ck-typed-ahead'
Keys '{ENTER}'
$ran = WaitFor { HeaderIn $pwsh 'echo ck-typed-ahead' } 30
Check 'C' 'type-ahead goes to the editor: its command ran' ($null -ne $ran)
Check 'C' 'and answers nothing: the question waits, nothing is written' (($null -ne (ById 'console.clipboard-question')) -and (ClipboardText) -eq 'ck-sentinel') "$(ClipboardText)"
Check 'C' 'Shift+F6 reaches the question' (FocusQuestion)
Keys '{TAB}'
Check 'C' 'Tab on the question answers nothing and keeps the focus' ([bool](QuestionFocused))
Keys '{ENTER}'
Check 'C' 'Tab, Enter on the focused question: Deny, and the bar closes' ([bool](WaitFor { if ($null -eq (ById 'console.clipboard-question')) { $true } } 10))
Start-Sleep -Seconds 2
Check 'C' 'denied: the clipboard is unchanged' ((ClipboardText) -eq 'ck-sentinel') "$(ClipboardText)"
[void](WaitFor { EditorFocusedIn $pwsh } 10)
TypeText ($pwshWrite -replace 'ck-clip-deny', 'ck-clip-again')
Keys '{ENTER}'
$again = WaitFor { ById 'console.clipboard-question' } 6
Check 'C' 'a denied kernel session is not asked again' ($null -eq $again) "$(QuestionPart 'text')"
Check 'C' 'and its writes change nothing' ((ClipboardText) -eq 'ck-sentinel') "$(ClipboardText)"

$bashWrite = 'printf ''\e]52;c;%s\a'' "$(printf ck-clip-allow | base64)"'
Keys '%{RIGHT}'
[void](WaitFor { EditorFocusedIn $bash } 10)
TypeText $bashWrite
Keys '{ENTER}'
$askedBash = WaitFor { if ((QuestionPart 'text') -match 'ck-clip-allow') { ById 'console.clipboard-question' } } 30
$seen = Get-Date
Check 'C' 'a Git Bash printf asks first' ($null -ne $askedBash) "$(QuestionPart 'headline') | $(QuestionPart 'text')"
# Assistive technology's default action (UI Automation Invoke) and a click within the grace
# time: nothing answers, and the focus stays in the editor.
$invoked = $false
try {
  (ById 'console.clipboard-question.allow').GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
  $invoked = $true
} catch { Log "Allow offers no Invoke: $_" }
[void](ClickId 'console.clipboard-question.allow')
$clickedAfter = ((Get-Date) - $seen).TotalMilliseconds
Start-Sleep -Seconds 1
Check 'C' 'Allow offers assistive technology its default action (Invoke)' $invoked
Check 'C' 'an Invoke and a click on Allow within the grace time answer nothing' (($null -ne (ById 'console.clipboard-question')) -and (ClipboardText) -eq 'ck-sentinel') "clicked $([int]$clickedAfter) ms after the bar was seen; $(ClipboardText)"
Check 'C' 'a click on the bar moves no focus' ([bool](EditorFocusedIn $bash))
Shot 'c-2-asked'
Start-Sleep -Milliseconds ($ClipboardGrace + 500)
[void](ClickId 'console.clipboard-question.allow')
$allowed = WaitFor { if ((ClipboardText) -eq 'ck-clip-allow') { $true } } 10
Check 'C' 'a click on Allow after the grace time allows it once: the window writes the text' ([bool]$allowed) "$(ClipboardText)"
Check 'C' 'the question is closed' ($null -eq (ById 'console.clipboard-question'))
[void](WaitFor { EditorFocusedIn $bash } 10)
TypeText ($bashWrite -replace 'ck-clip-allow', 'ck-clip-second')
Keys '{ENTER}'
$second = WaitFor { if ((ClipboardText) -eq 'ck-clip-second') { $true } } 15
Check 'C' 'the next write of the kernel session goes without asking' ([bool]$second -and $null -eq (ById 'console.clipboard-question')) "$(ClipboardText)"
Shot 'c-3-allowed'

# ---- R: resize by keyboard ------------------------------------------------------------------------
Keys '%{LEFT}'
[void](WaitFor { EditorFocusedIn $pwsh } 10)
$before = (PaneById $pwsh).Rect.Width
Keys '%+{RIGHT}'
Keys '%+{RIGHT}'
Keys '%+{RIGHT}'
$wider = WaitFor { $w = (PaneById $pwsh).Rect.Width; if ($w -gt $before + 30) { $w } } 10
Check 'R' 'Alt+Shift+Right widens the focused pane' ($null -ne $wider) "$before -> $((PaneById $pwsh).Rect.Width)"
Shot 'w-2-resized'

# ---- M: restart kernel ----------------------------------------------------------------------------
[void](WaitFor { EditorFocusedIn $pwsh } 10)
TypeText 'exit'
Keys '{ENTER}'
$endedHeader = WaitFor { $p = PaneById $pwsh; if ($p.Header -match 'ended') { $p.Header } } 60
Check 'M' 'exit ends the kernel; the notebook stays' ($null -ne $endedHeader) "$((PaneById $pwsh).Header)"
Shot 'm-1-ended'
[void](ClickId "console.pane.$pwsh.menu")
$menu = WaitFor { ById 'console.dialog' } 10
Check 'M' 'the notebook menu opens' ($null -ne $menu)
[void](ClickId 'console.dialog.action.restart-kernel')
$restarted = WaitFor { if (@(NoticesIn $pwsh) -contains 'Kernel restarted') { $true } } 60
Check 'M' 'a "Kernel restarted" cell appears' ([bool]$restarted) "$(@(NoticesIn $pwsh) -join '; ')"
$live = WaitFor { $p = PaneById $pwsh; if ($p.Header -match 'pwsh|powershell' -and $p.Header -notmatch 'starting|ended') { $p.Header } } 120
Check 'M' 'a new kernel session serves the notebook' ($null -ne $live) "$((PaneById $pwsh).Header)"
Shot 'm-2-restarted'
$where = RunIn $pwsh '(Get-Location).Path'
Check 'M' 'execution numbers start again at 1' ($where -and $where.Label -match '^run 1,') "$($where.Label)"
$dir = if ($where) { WaitFor { $o = OutputIn $pwsh $where.Cell; if ($o -and $o.Contains((Split-Path $Repo -Leaf))) { $o } } 15 }
Check 'M' 'the new kernel starts in the last working directory' ($null -ne $dir) "$(if ($where) { OutputIn $pwsh $where.Cell })"
Check 'M' 'earlier cells and runs remain' ($null -ne (HeaderIn $pwsh '$PSVersionTable.PSVersion.Major'))
Shot 'm-3-after'

# ---- C2: the question from a running program (Ctrl+Shift+F6), in the restarted kernel ------------
# The restarted PowerShell is a new kernel session: it asks again. Its write comes from a
# command that keeps running (it waits for a line), so the live cell has the keyboard.
Set-Clipboard -Value 'ck-sentinel'
$liveWrite = "[Console]::Out.Write([char]27 + ']52;c;' + [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes('ck-clip-live')) + [char]7); [void][Console]::ReadLine()"
# Start from a known state, whatever scenario M left: no dialog open, the PowerShell editor
# focused (a click on it).
if (ById 'console.dialog') {
  Keys '{ESC}'
  [void](WaitFor { if ($null -eq (ById 'console.dialog')) { $true } } 5)
}
$pwshPane = PaneById $pwsh
$pwshEditor = if ($pwshPane) { Within $pwshPane.Element 'console.input-editor' }
if ($pwshEditor -and -not (EditorFocusedIn $pwsh)) { ClickCenter $pwshEditor }
Check 'C2' 'the PowerShell editor has the keyboard' ([bool](WaitFor { EditorFocusedIn $pwsh } 10))
TypeText $liveWrite
Keys '{ENTER}'
$askedLive = WaitFor { if ((QuestionPart 'text') -match 'ck-clip-live') { ById 'console.clipboard-question' } } 30
Check 'C2' 'the restarted kernel session asks again' ($null -ne $askedLive) "$(QuestionPart 'headline') | $(QuestionPart 'text')"
Check 'C2' 'the running program keeps the keyboard' ((-not (EditorFocusedIn $pwsh)) -and -not (QuestionFocused))
Keys '^+{F6}'
Check 'C2' 'Ctrl+Shift+F6 from the running program reaches the question' ([bool](WaitFor { if (QuestionFocused) { $true } } 5))
Check 'C2' 'and answers nothing' (($null -ne (ById 'console.clipboard-question')) -and (ClipboardText) -eq 'ck-sentinel') "$(ClipboardText)"
Start-Sleep -Milliseconds ($ClipboardGrace + 500)
Keys '%a'
$allowedLive = WaitFor { if ((ClipboardText) -eq 'ck-clip-live') { $true } } 10
Check 'C2' 'Alt+A then allows: the window writes the text' ([bool]$allowedLive) "$(ClipboardText)"
Shot 'c2-allowed'
# The program still waits for its line: give it one.
Keys '{ENTER}'
Check 'C2' 'the program gets its line and ends; the editor has the keyboard again' ([bool](WaitFor { EditorFocusedIn $pwsh } 20))

# ---- L: close a view ------------------------------------------------------------------------------
$workspaceItem = Matching $script:win '^console\.sidebar\.workspace\.[0-9a-f-]+$' | Select-Object -First 1
$workspace = $workspaceItem.Current.AutomationId.Substring('console.sidebar.workspace.'.Length)
[void](ClickId "console.sidebar.workspace.$workspace.new-view")
[void](WaitFor { ById 'console.dialog.name' } 10)
Keys '{ENTER}'
$other = WaitFor { ViewIdNamed 'View 2' } 15
Check 'L' 'a second view is created' ($null -ne $other)
[void](WaitFor { ById 'console.content.empty' } 10)
[void](ClickId "console.sidebar.view.$main")
[void](WaitFor { @(Panes).Count -eq 2 } 15)
[void](ClickId "console.pane.$bash.menu")
[void](ClickId 'console.dialog.action.show-in-view')
[void](ClickId "console.dialog.view.$other")
Start-Sleep -Seconds 1
[void](ClickId "console.sidebar.view.$main.close")
$closeDialog = WaitFor { ById 'console.dialog' } 10
$pwshKernelRow = Matching $script:win '^console\.dialog\.kernel\.[0-9a-f-]+$' | Select-Object -First 1
$unaffected = ById 'console.dialog.unaffected'
$rowText = if ($pwshKernelRow) { $pwshKernelRow.Current.Name } else { '' }
$unaffectedText = if ($unaffected) { $unaffected.Current.Name } else { '' }
Check 'L' 'the dialog lists the exclusive kernel with Keep running and End' (($null -ne $closeDialog) -and $rowText -match 'PowerShell' -and @(Matching $script:win '^console\.dialog\.kernel\.[0-9a-f-]+\.(keep|end)$').Count -eq 2) "$rowText"
Check 'L' 'the shared kernel is listed as unaffected' ($unaffectedText -match 'Git Bash') "$unaffectedText"
Shot 'l-1-dialog'
[void](ClickId 'console.dialog.confirm')
$detached = WaitFor { $k = KernelsText; if ($k -match '1 detached') { $k } } 20
Check 'L' 'Keep running leaves the exclusive kernel detached' ($null -ne $detached) "$(KernelsText)"
$shownOther = WaitFor { $p = @(Panes); if ($p.Count -eq 1 -and $p[0].Header -match 'bash') { $p } } 15
Check 'L' 'the window shows the other view' ($null -ne $shownOther) "$(@(Panes) | ForEach-Object { $_.Header })"
Shot 'l-2-closed'

# ---- P: the layout survives a GUI restart ---------------------------------------------------------
[void](ClickId "console.sidebar.closed.$workspace")
[void](ClickId "console.sidebar.closed-view.$main.reopen")
$reopened = WaitFor { $p = @(Panes); if ($p.Count -eq 2) { $p } } 20
Check 'P' 'the closed view is reopened with its panes' ($null -ne $reopened) "$(@(Panes) | ForEach-Object { $_.Header })"
Keys '%{RIGHT}'
[void](WaitFor { EditorFocusedIn $bash } 10)
$layout = @(Panes)
Start-Sleep -Seconds 2
Shot 'p-1-before-close'
Check 'P' 'the window closes by itself' (CloseConsole)
Start-Sleep -Seconds 3
if (-not (StartConsole)) { Check 'P' 'the window opens again' $false; Finish 2 }
$again = WaitFor { $p = @(Panes); if ($p.Count -eq 2) { $p } } 60
$same = ($null -ne $again) -and $again[0].Id -eq $layout[0].Id -and $again[1].Id -eq $layout[1].Id
Check 'P' 'the same view and panes come back' $same "$(@(Panes) | ForEach-Object { $_.Id })"
$widths = ($null -ne $again) -and [Math]::Abs($again[0].Rect.Width - $layout[0].Rect.Width) -le 12
Check 'P' 'with the same widths' $widths "$($layout[0].Rect.Width) -> $(if ($again) { $again[0].Rect.Width })"
Check 'P' 'and the same focused pane' ([bool](WaitFor { EditorFocusedIn $bash } 20))
$alive = WaitFor { $p = PaneById $pwsh; if ($p -and $p.Header -match 'pwsh|powershell' -and $p.Header -notmatch 'ended|lost') { $p.Header } } 30
Check 'P' 'the kernels kept running while no window was open' ($null -ne $alive) "$((PaneById $pwsh).Header)"
Shot 'p-2-restored'

# ---- K: the keyboard alone (spec §3.1, §8.3, §8.5, F-018) -----------------------------------------
# Every step from here on is a key: nothing is clicked.
function PaletteOpen { return $null -ne (ById 'console.palette') }
function PaletteItem([string] $name) { return ById "console.palette.item.$name" }
function PaletteItemName([string] $name) {
  $item = PaletteItem $name
  if ($item) { return $item.Current.Name } else { return '' }
}
function OpenPalette {
  Keys '^+p'
  return [bool](WaitFor { PaletteOpen } 10)
}
# Ctrl+Shift+P, what is typed, Enter: the palette closes and the command runs.
function RunCommand([string] $query) {
  if (-not (OpenPalette)) { Log "the palette did not open for '$query'"; return $false }
  TypeText $query
  Start-Sleep -Milliseconds 300
  Keys '{ENTER}'
  return [bool](WaitFor { -not (PaletteOpen) } 10)
}
function DialogTitle {
  $title = ById 'console.dialog.title'
  if ($title) { return $title.Current.Name } else { return '' }
}
function NameInDialog([string] $name) {
  [void](WaitFor { ById 'console.dialog.name' } 10)
  Keys '^a'
  TypeText $name
  Keys '{ENTER}'
  [void](WaitFor { if ($null -eq (ById 'console.dialog')) { $true } } 10)
}
function WorkspaceNamed([string] $name) {
  foreach ($element in (Matching $script:win '^console\.sidebar\.workspace\.[0-9a-f-]+$')) {
    if ($element.Current.Name -eq $name) { return $element }
  }
  return $null
}
function FieldFocused {
  $field = Within (ById 'console.palette') 'console.input-editor'
  return ($null -ne $field) -and $field.Current.HasKeyboardFocus
}

# The palette over the Git Bash editor (P left the focus there).
[void](WaitFor { EditorFocusedIn $bash } 10)
Check 'K' 'Ctrl+Shift+P opens the command palette' (OpenPalette)
$paletteName = if (ById 'console.palette') { (ById 'console.palette').Current.Name } else { '' }
Check 'K' 'the palette is a dialog named Command palette, its field has the keyboard' (($paletteName -eq 'Command palette') -and (FieldFocused)) "$paletteName"
Check 'K' 'commands are listed with their keys' ((PaletteItemName 'workbench::SplitRight') -eq 'Split right, Alt+Shift+D') "$(PaletteItemName 'workbench::SplitRight')"
$listed = @(Matching (ById 'console.palette.list') '^console\.palette\.item\.').Count
$paneBottom = (ById 'console.palette').Current.BoundingRectangle.Bottom
$windowBottom = $script:win.Current.BoundingRectangle.Bottom
Check 'K' 'the palette shows the rows that fit the window' (($listed -ge 3) -and ($paneBottom -le $windowBottom)) "$listed rows, palette bottom $paneBottom, window bottom $windowBottom"
Shot 'k-1-palette'
# A command further down the list: typing brings it up.
TypeText 'clipboard'
Start-Sleep -Milliseconds 500
Check 'K' 'the clipboard question command shows Ctrl+Shift+F6' ((PaletteItemName 'workbench::AnswerClipboardQuestion') -match 'Ctrl\+Shift\+F6') "$(PaletteItemName 'workbench::AnswerClipboardQuestion')"
Keys '^a'
TypeText 'split'
Start-Sleep -Milliseconds 500
$firstItem = @(Matching (ById 'console.palette.list') '^console\.palette\.item\.') | Select-Object -First 1
Check 'K' 'typing narrows the list' ($firstItem -and $firstItem.Current.Name -match '^Split') "$(if ($firstItem) { $firstItem.Current.Name })"
Shot 'k-2-filtered'
Keys '{ESC}'
Check 'K' 'Escape closes the palette and gives the focus back' ([bool](WaitFor { if (-not (PaletteOpen) -and (EditorFocusedIn $bash)) { $true } } 10))

# A workspace and a view, from the palette.
$madeWorkspace = RunCommand 'new workspace'
Check 'K' 'New workspace asks for a name' ($madeWorkspace -and (DialogTitle) -eq 'New workspace') "$(DialogTitle)"
NameInDialog 'Keys'
Check 'K' 'the workspace is created with an empty view, shown' ([bool](WaitFor { if ((WorkspaceNamed 'Keys') -and (ById 'console.content.empty')) { $true } } 20))
$madeView = RunCommand 'new view'
Check 'K' 'New view asks for a name' ($madeView -and (DialogTitle) -eq 'New view') "$(DialogTitle)"
NameInDialog 'Walk'
$walk = WaitFor { ViewIdNamed 'Walk' } 20
Check 'K' 'the view is created and shown' (($null -ne $walk) -and $null -ne (ById 'console.content.empty'))

# Notebooks with two profiles, and a split.
Keys '^+n'
[void](WaitFor { ById 'console.dialog' } 10)
Check 'K' 'Ctrl+Shift+N, the arrows and Enter choose PowerShell' (ChooseProfile 'PowerShell')
$kPwsh = WaitFor { $p = @(Panes); if ($p.Count -eq 1 -and $p[0].Header -match 'pwsh|powershell' -and $p[0].Header -notmatch 'starting') { $p[0].Id } } 120
Check 'K' 'a PowerShell notebook fills the view' ($null -ne $kPwsh) "$(@(Panes) | ForEach-Object { $_.Header })"
[void](WaitFor { EditorFocusedIn $kPwsh } 15)
Keys '^+n'
[void](WaitFor { ById 'console.dialog' } 10)
Check 'K' 'and Git Bash beside it' (ChooseProfile 'Git Bash')
$kBash = WaitFor { $p = @(Panes); if ($p.Count -eq 2 -and $p[1].Header -match 'bash' -and $p[1].Header -notmatch 'starting') { $p[1].Id } } 120
Check 'K' 'a Git Bash notebook opens to the right' ($null -ne $kBash) "$(@(Panes) | ForEach-Object { $_.Header })"
[void](WaitFor { EditorFocusedIn $kBash } 15)
Keys '%+s'
$three = WaitFor { $p = @(Panes); if ($p.Count -eq 3) { $p } } 120
$below = if ($three) { $three | Where-Object { $_.Id -ne $kPwsh -and $_.Id -ne $kBash } | Select-Object -First 1 }
$top = PaneById $kBash
Check 'K' 'Alt+Shift+S splits Git Bash downwards' (($null -ne $below) -and $top -and ($below.Rect.Y -ge ($top.Rect.Y + $top.Rect.Height - 2)) -and [Math]::Abs($below.Rect.X - $top.Rect.X) -le 2) "$(@(Panes) | ForEach-Object { "$($_.Header) $($_.Rect)" })"
$kDown = if ($below) { $below.Id }
[void](WaitFor { $p = PaneById $kDown; if ($p -and $p.Header -notmatch 'starting') { $true } } 120)
Shot 'k-3-three-panes'

# The focus moves by keyboard.
Check 'K' 'the new pane below has the focus' ([bool](WaitFor { EditorFocusedIn $kDown } 15))
Keys '%{UP}'
Check 'K' 'Alt+Up moves the focus to the pane above' ([bool](WaitFor { EditorFocusedIn $kBash } 10))
Keys '%{LEFT}'
Check 'K' 'Alt+Left moves it to PowerShell' ([bool](WaitFor { EditorFocusedIn $kPwsh } 10))
Keys '+{F6}'
# The sidebar's tree reports the entry under its cursor as the focused element.
function FocusedId {
  try { return [System.Windows.Automation.AutomationElement]::FocusedElement.Current.AutomationId } catch { return '' }
}
$inSidebar = WaitFor { $id = FocusedId; if ($id -match '^console\.sidebar') { $id } } 10
Check 'K' 'Shift+F6 from the first pane reaches the sidebar' ($null -ne $inSidebar) "$(FocusedId)"
Keys '{F6}'
Check 'K' 'F6 goes back to the first pane' ([bool](WaitFor { EditorFocusedIn $kPwsh } 10))

# Resize, and run a command.
$narrow = (PaneById $kPwsh).Rect.Width
Keys '%+{RIGHT}'
Keys '%+{RIGHT}'
Keys '%+{RIGHT}'
$widened = WaitFor { $w = (PaneById $kPwsh).Rect.Width; if ($w -gt $narrow + 30) { $w } } 10
Check 'K' 'Alt+Shift+Right widens the PowerShell pane' ($null -ne $widened) "$narrow -> $((PaneById $kPwsh).Rect.Width)"
$ran = RunIn $kPwsh 'Write-Output k-walk-ran'
$ranOut = if ($ran) { WaitFor { $o = OutputIn $kPwsh $ran.Cell; if ($o -match 'k-walk-ran') { $o } } 15 }
Check 'K' 'a command runs' ($null -ne $ranOut) "$(if ($ran) { $ran.Label })"

# A running program: it takes the keyboard; Escape leaves it, Ctrl+Shift+Up enters it again;
# the palette opens over it and its "Send the next key" gives the program an Escape.
$liveCommand = '$k = [Console]::ReadLine(); Write-Output k-got-$k'
[void](WaitFor { EditorFocusedIn $kPwsh } 10)
TypeText $liveCommand
Keys '{ENTER}'
$running = WaitFor { $h = HeaderIn $kPwsh $liveCommand; if ($h -and $h.Label -match '(^|, )running(,|$)') { $h } } 30
Check 'K' 'a running program takes the keyboard' (($null -ne $running) -and [bool](WaitFor { if (-not (EditorFocusedIn $kPwsh)) { $true } } 10)) "$(if ($running) { $running.Label })"
Keys '{ESC}'
Check 'K' 'Escape gives the keyboard to the editor' ([bool](WaitFor { EditorFocusedIn $kPwsh } 5))
Keys '^+{UP}'
Check 'K' 'Ctrl+Shift+Up gives it back to the program' ([bool](WaitFor { if (-not (EditorFocusedIn $kPwsh)) { $true } } 5))
$overLive = OpenPalette
TypeText 'send'
Start-Sleep -Milliseconds 500
Check 'K' 'the palette opens over the running program, with its commands' ($overLive -and $null -ne (PaletteItem 'notebook::SendEscape') -and $null -ne (PaletteItem 'notebook::SendNextKey')) "$(PaletteItemName 'notebook::SendEscape') | $(PaletteItemName 'notebook::SendNextKey')"
Shot 'k-4-palette-over-program'
Keys '^a'
TypeText 'send the next key'
Start-Sleep -Milliseconds 300
Keys '{ENTER}'
[void](WaitFor { -not (PaletteOpen) } 10)
Keys '{ESC}'
Start-Sleep -Milliseconds 1200
Check 'K' 'after Send the next key, Escape is the program''s: the live cell keeps the keyboard' (-not (EditorFocusedIn $kPwsh))
TypeText 'answer'
Keys '{ENTER}'
$finished = WaitFor { $h = HeaderIn $kPwsh $liveCommand; if ($h -and $h.Label -notmatch '(^|, )(running|queued)(,|$)') { $h } } 30
$answer = if ($finished) { WaitFor { $o = OutputIn $kPwsh $finished.Cell; if ($o -match 'k-got-answer') { $o } } 15 }
Check 'K' 'the program read its line and ended; the editor has the keyboard again' (($null -ne $answer) -and [bool](WaitFor { EditorFocusedIn $kPwsh } 10)) "$(if ($finished) { OutputIn $kPwsh $finished.Cell })"
Shot 'k-5-program-done'

# Close the view through its dialog: its three kernels keep running, detached.
$closing = RunCommand 'close view'
[void](WaitFor { ById 'console.dialog' } 10)
$rows = @(Matching $script:win '^console\.dialog\.kernel\.[0-9a-f-]+$')
$closeTitle = 'Close view ' + [char]0x201C + 'Walk' + [char]0x201D + '?'
Check 'K' 'Close view asks, listing the three kernels' ($closing -and (DialogTitle) -eq $closeTitle -and $rows.Count -eq 3) "$(DialogTitle) | $($rows.Count) rows"
Shot 'k-6-close-view'
Keys '{ENTER}'
$detachedK = WaitFor { $k = KernelsText; if ($k -match '3 detached') { $k } } 20
Check 'K' 'Enter keeps them running, detached, and the view closes' (($null -ne $detachedK) -and $null -eq (ById 'console.dialog') -and $null -eq (ViewIdNamed 'Walk')) "$(KernelsText)"
Shot 'k-7-closed'

# A keymap file (spec §10.6): its bad entry is one notice; its keys apply.
$configDir = Join-Path $env:APPDATA "Console-$Channel"
New-Item -ItemType Directory -Force -Path $configDir | Out-Null
$keymap = @'
[bindings]
"palette::Toggle" = ["ctrl-shift-p", "f1"]
"workbench::CloseView" = "ctrl-alt-w"
"workbench::NoSuchCommand" = "f9"
'@
[IO.File]::WriteAllText((Join-Path $configDir 'keymap.toml'), $keymap)
Check 'K' 'the window closes by itself' (CloseConsole)
Start-Sleep -Seconds 3
if (-not (StartConsole)) { Check 'K' 'the window opens again with a keymap file' $false; Finish 2 }
$notice = WaitFor { $t = ById 'console.toast'; if ($t -and $t.Current.Name -match 'NoSuchCommand') { $t.Current.Name } } 30
Check 'K' 'a keymap file with a bad entry is one notice; the window opens' ($null -ne $notice) "$notice"
Shot 'k-8-keymap-notice'
Start-Sleep -Seconds 2
Keys '{F1}'
Check 'K' 'the file''s key F1 opens the palette' ([bool](WaitFor { PaletteOpen } 10))
TypeText 'close view'
Start-Sleep -Milliseconds 500
Check 'K' 'the palette shows the file''s key for Close view' ((PaletteItemName 'workbench::CloseView') -eq 'Close view, Ctrl+Alt+W') "$(PaletteItemName 'workbench::CloseView')"
Shot 'k-9-keymap-keys'
Keys '{ESC}'
Remove-Item -Path (Join-Path $configDir 'keymap.toml') -Force -ErrorAction SilentlyContinue

[void](CloseConsole)
Finish 0
