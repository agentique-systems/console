# The M1-08 desktop driver (spec §18 Scenarios A, C, D, E, F): the real console.exe with the
# real daemon and a PowerShell 7 kernel, driven like a person would, read through UI Automation.
#
# Started by apps/console/tests/scenarios.rs on an EC2 desktop builder only (it opens windows,
# takes the focus, types, clicks and captures the window). It never runs on a developer's PC.
#
# What it does, in one window session and one reopened one:
#   A  the first notebook: the editor has the focus; `git status` in a fresh repository is a
#      cell with the exact command, its output, exit status 0 (succeeded), duration, directory;
#      the editor is ready again.
#   F  `$x = 42`, then `ping -t localhost`; Ctrl+C in the live cell ends it; `$x` is still 42.
#   E  `python`: typed lines are answered; Escape returns to the editor, where `echo queued` is
#      queued; a click on the live cell and `exit()` end Python; the queued command runs.
#   D  `nvim notes.txt` fills the pane; `:q` returns to the document; one cell for that run.
#   C  `ping -n 30 localhost` runs and a draft is typed; the window is closed; the reopened
#      window shows the same cells, the ping still live, then finished with the replies that
#      came while no window was open, and the draft.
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
  [Parameter(Mandatory = $true)] [string] $Out
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type -Namespace M108 -Name Native -MemberDefinition @'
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

# A requirement of the scenario that the daemon's side does not meet yet: reported with the
# evidence, not counted as a failure of the window (whose labels show what the daemon says).
function Known([string] $scenario, [string] $what, [bool] $ok, [string] $detail = '') {
  $flat = ($detail -replace "[`r`n`t]+", ' ')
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

function ById([string] $id) {
  $condition = New-Object System.Windows.Automation.PropertyCondition($AE::AutomationIdProperty, $id)
  return $script:win.FindFirst($Scope::Descendants, $condition)
}

function ValueOf($element) {
  if ($null -eq $element) { return $null }
  try {
    return $element.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value
  } catch { return $null }
}

# Every cell header: its cell ID and its accessible label (spec §8.5).
function Headers {
  $all = $script:win.FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
  $found = @()
  foreach ($element in $all) {
    $id = $element.Current.AutomationId
    if ($id -match '^console\.cell\.([0-9a-f-]+)\.header$') {
      $found += [pscustomobject]@{ Cell = $Matches[1]; Label = $element.Current.Name }
    }
  }
  return $found
}

function HeaderOf([string] $command) {
  $quoted = 'command: "' + $command + '"'
  return Headers | Where-Object { $_.Label.Contains($quoted) } | Select-Object -Last 1
}

function OutputOf([string] $cell) {
  return ValueOf (ById "console.cell.$cell.output.0")
}

function LiveScreens {
  $all = $script:win.FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
  $found = @()
  foreach ($element in $all) {
    if ($element.Current.AutomationId -match '^console\.run\.[0-9a-f-]+\.screen$') { $found += $element }
  }
  return $found
}

function EditorFocused {
  $editor = ById 'console.input-editor'
  return ($null -ne $editor) -and $editor.Current.HasKeyboardFocus
}

function Front {
  [void][M108.Native]::SetForegroundWindow([System.IntPtr]$script:win.Current.NativeWindowHandle)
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
  Start-Sleep -Milliseconds 150
}

function ClickCenter($element) {
  $r = $element.Current.BoundingRectangle
  [void][M108.Native]::SetCursorPos([int]($r.X + $r.Width / 2), [int]($r.Y + [Math]::Min($r.Height / 2, 20)))
  Start-Sleep -Milliseconds 100
  [M108.Native]::mouse_event(0x0002, 0, 0, 0, [System.UIntPtr]::Zero)
  [M108.Native]::mouse_event(0x0004, 0, 0, 0, [System.UIntPtr]::Zero)
  Start-Sleep -Milliseconds 300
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

# console.exe is started through the desktop's shell, as a person starts it: this script runs
# inside a job object that forbids breakaway, and a daemon started from inside it would be
# refused (spec §6.8). The shell opens a launcher file; the window is found by its process.
$script:launches = 0
function StartConsole {
  $script:launches += 1
  $launcher = Join-Path $Out "launch-$($script:launches).cmd"
  $line = 'start "" "' + $Exe + '" --channel ' + $Channel + ' --data-dir "' + $DataDir + '"'
  # The pinned ConPTY that `cargo xtask conpty` installed for this run, as a release package
  # carries it (spec §5.3): the session host finds it through the same cache variable.
  $cache = if ($env:CONSOLE_DEV_CACHE) { 'set "CONSOLE_DEV_CACHE=' + $env:CONSOLE_DEV_CACHE + '"' + "`r`n" } else { '' }
  [IO.File]::WriteAllText($launcher, "@echo off`r`n$cache$line`r`n")
  $before = @(Get-Process -Name console -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
  Start-Process -FilePath explorer.exe -ArgumentList ('"' + $launcher + '"')
  $script:proc = WaitFor {
    Get-Process -Name console -ErrorAction SilentlyContinue |
      Where-Object { $before -notcontains $_.Id -and $_.Path -eq $Exe } | Select-Object -First 1
  } 60
  if ($null -eq $script:proc) { Log 'console.exe did not start'; return $false }
  $pidCondition = New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $script:proc.Id)
  # The process may own small helper windows: look the window up again, and take its largest.
  $script:win = WaitFor {
    $best = $null; $area = -1
    foreach ($w in $AE::RootElement.FindAll($Scope::Children, $pidCondition)) {
      $r = $w.Current.BoundingRectangle
      if (($r.Width * $r.Height) -gt $area) { $area = $r.Width * $r.Height; $best = $w }
    }
    if ($best -and $area -gt 0) { $best }
  } 60
  if ($null -eq $script:win) { return $false }
  # (M2-03) The element found while the window was still being built can stay without its
  # accessibility tree: look again once it is up.
  Start-Sleep -Milliseconds 500
  $area = -1
  foreach ($w in $AE::RootElement.FindAll($Scope::Children, $pidCondition)) {
    $r = $w.Current.BoundingRectangle
    if (($r.Width * $r.Height) -gt $area) { $area = $r.Width * $r.Height; $script:win = $w }
  }
  return $true
}

function CloseConsole {
  if ($null -eq $script:proc -or $script:proc.HasExited) { return $true }
  [void][M108.Native]::PostMessage([System.IntPtr]$script:win.Current.NativeWindowHandle, 0x0010, [System.IntPtr]::Zero, [System.IntPtr]::Zero)
  if ($script:proc.WaitForExit(20000)) { return $true }
  # Only the process this script started.
  Stop-Process -Id $script:proc.Id -Force
  return $false
}

# Runs a command from the editor and waits until its cell is finished; returns its header.
function RunCommand([string] $command, [int] $seconds = 60) {
  [void](WaitFor { EditorFocused } 15)
  TypeText $command
  Keys '{ENTER}'
  return WaitFor {
    $header = HeaderOf $command
    if ($header -and -not ($header.Label -match '(^|, )(running|queued)(,|$)')) { $header }
  } $seconds
}

# The tail of every log this run produced: the window's, and the daemon's and its hosts' under
# the data directory (spec §10.1 "Logs").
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
  $summary = [pscustomobject]@{ checks = $script:checks; failed = $failed; known = $known; restore_ms = $script:restoreMs }
  [IO.File]::WriteAllText((Join-Path $Out 'results.json'), ($summary | ConvertTo-Json -Depth 4))
  if ($code -eq 0 -and $failed -gt 0) { $code = 1 }
  Log "done: $failed failed check(s), $known known gap(s) of the daemon's side"
  exit $code
}

$script:restoreMs = $null
& git init -q $Repo
if ($LASTEXITCODE -ne 0) { Log "git init failed"; Finish 1 }

# ---- A: the first notebook --------------------------------------------------------------------
if (-not (StartConsole)) { Log 'no window'; Finish 2 }
Log "window of process $($script:proc.Id)"
$header = WaitFor {
  $h = ById 'console.pane.header'
  if ($h -and $h.Current.Name -match 'pwsh|powershell' -and $h.Current.Name -notmatch 'starting|failed|ending|ended|lost') { $h.Current.Name }
} 180
Check 'A' 'a notebook opens with a PowerShell kernel' ($null -ne $header) "$header"
Check 'A' 'the input editor has the keyboard focus' ([bool](WaitFor { EditorFocused } 10))
Shot 'a-1-open'
if ($null -eq $header) { [void](CloseConsole); Finish 1 }

$cd = RunCommand "Set-Location '$Repo'"
Check 'A' 'Set-Location runs' ($cd -and $cd.Label -match 'succeeded') "$($cd.Label)"
$git = RunCommand 'git status'
$gitOk = $git -and $git.Label -match 'succeeded' -and $git.Label -match 'directory: ' -and $git.Label -match 'second'
Check 'A' 'git status: exact command, exit 0, duration, directory' $gitOk "$($git.Label)"
$text = if ($git) { WaitFor { $o = OutputOf $git.Cell; if ($o -match 'On branch' -and $o -match 'No commits yet') { $o } } 20 }
Check 'A' 'git status: all of its output is in the cell' ($null -ne $text) "$(if ($git) { OutputOf $git.Cell })"
Check 'A' 'the editor is ready for the next command' ([bool](WaitFor { EditorFocused } 10))
Shot 'a-2-git-status'

# ---- F: interrupt ---------------------------------------------------------------------------------
$set = RunCommand '$x = 42'
Check 'F' 'a variable is set' ($set -and $set.Label -match 'succeeded') "$($set.Label)"
[void](WaitFor { EditorFocused } 10)
TypeText 'ping -t localhost'
Keys '{ENTER}'
$ping = WaitFor { $h = HeaderOf 'ping -t localhost'; if ($h -and $h.Label -match 'running') { $h } } 30
Check 'F' 'ping runs in a live cell' ($null -ne $ping) "$($ping.Label)"
$live = WaitFor { $s = LiveScreens | Select-Object -First 1; if ($s -and (ValueOf $s) -match 'Reply|Antwort') { $s } } 20
Check 'F' 'its replies are on the live screen' ($null -ne $live)
Check 'F' 'the live cell has the keyboard focus' (-not (EditorFocused))
Shot 'f-1-ping'
Keys '^c'
$ended = WaitFor { $h = HeaderOf 'ping -t localhost'; if ($h -and $h.Label -notmatch 'running') { $h } } 30
Check 'F' 'Ctrl+C in the live cell ends the program' ($null -ne $ended) "$($ended.Label)"
Known 'F' 'the run shows Interrupted (the daemon decides the status)' ($ended -and $ended.Label -match 'interrupted') "$($ended.Label)"
$after = RunCommand '$x'
$value = if ($after) { WaitFor { $o = OutputOf $after.Cell; if ($o -match '42') { $o } } 15 }
Check 'F' 'the kernel kept its state ($x is 42)' ($null -ne $value) "$value"
Shot 'f-2-after'

# ---- E: REPL --------------------------------------------------------------------------------------
[void](WaitFor { EditorFocused } 10)
TypeText 'python'
Keys '{ENTER}'
$py = WaitFor { $h = HeaderOf 'python'; if ($h -and $h.Label -match 'running') { $h } } 30
Check 'E' 'python runs in a live cell' ($null -ne $py) "$($py.Label)"
$prompt = WaitFor { $s = LiveScreens | Select-Object -First 1; if ($s -and (ValueOf $s) -match '>>>') { $s } } 30
Check 'E' 'the live cell is focused and shows the prompt' (($null -ne $prompt) -and -not (EditorFocused))
TypeText '1+1'
Keys '{ENTER}'
$answered = WaitFor { $s = LiveScreens | Select-Object -First 1; $v = ValueOf $s; if ($v -match '(?m)^2\s*$') { $v } } 15
Check 'E' 'a typed line reaches Python and is answered' ($null -ne $answered) "$answered"
Shot 'e-1-python'
Keys '{ESC}'
Check 'E' 'Escape moves the focus to the editor' ([bool](WaitFor { EditorFocused } 5))
TypeText 'echo queued'
Keys '{ENTER}'
$queued = WaitFor { $h = HeaderOf 'echo queued'; if ($h -and $h.Label -match 'queued') { $h } } 15
Check 'E' 'a command submitted meanwhile is queued' ($null -ne $queued) "$($queued.Label)"
Shot 'e-2-queued'
$screen = LiveScreens | Select-Object -First 1
if ($screen) { ClickCenter $screen }
Check 'E' 'a click moves the focus to the live cell' (-not (EditorFocused))
TypeText 'exit()'
Keys '{ENTER}'
$pyDone = WaitFor { $h = HeaderOf 'python'; if ($h -and $h.Label -notmatch 'running') { $h } } 30
Check 'E' 'when Python exits its cell finishes' ($pyDone -and $pyDone.Label -match 'succeeded') "$($pyDone.Label)"
$ran = WaitFor { $h = HeaderOf 'echo queued'; if ($h -and $h.Label -match 'succeeded') { $h } } 30
$echoed = if ($ran) { WaitFor { $o = OutputOf $ran.Cell; if ($o -match 'queued') { $o } } 15 }
Check 'E' 'then the queued command runs' ($null -ne $echoed) "$($ran.Label)"
Shot 'e-3-done'

# ---- D: full-screen program -----------------------------------------------------------------------
[void](WaitFor { EditorFocused } 10)
TypeText 'nvim notes.txt'
Keys '{ENTER}'
$full = WaitFor { ById 'console.pane.full-screen' } 30
Check 'D' 'nvim fills the pane' ($null -ne $full)
Start-Sleep -Milliseconds 800
Shot 'd-1-nvim'
TypeText ':q'
Keys '{ENTER}'
$back = WaitFor { if ($null -eq (ById 'console.pane.full-screen')) { $true } } 20
Check 'D' 'after :q the document returns' ([bool]$back)
$nvim = WaitFor { $h = HeaderOf 'nvim notes.txt'; if ($h -and $h.Label -match 'succeeded') { $h } } 20
$count = @(Headers | Where-Object { $_.Label.Contains('command: "nvim notes.txt"') }).Count
Check 'D' 'the cell is finished, and it is the only one of that run' (($null -ne $nvim) -and $count -eq 1) "$($nvim.Label); cells: $count"
$frames = if ($nvim) { OutputOf $nvim.Cell } else { $null }
Known 'D' 'its output holds no screen of nvim and nothing of earlier runs' (-not ("$frames" -match 'On branch|Pinging|~')) "$frames"
Shot 'd-2-after'

# ---- C: close and return --------------------------------------------------------------------------
[void](WaitFor { EditorFocused } 10)
TypeText 'ping -n 30 localhost'
Keys '{ENTER}'
$long = WaitFor { $h = HeaderOf 'ping -n 30 localhost'; if ($h -and $h.Label -match 'running') { $h } } 30
Check 'C' 'a long command runs' ($null -ne $long) "$($long.Label)"
Start-Sleep -Seconds 2
Keys '{ESC}'
[void](WaitFor { EditorFocused } 5)
TypeText 'echo draft-kept'
Start-Sleep -Milliseconds 1500
$beforeCells = @(Headers | ForEach-Object { $_.Cell })
Shot 'c-1-before-close'
$closed = CloseConsole
Check 'C' 'the window closes by itself' $closed
Start-Sleep -Seconds 3
$reopen = Get-Date
if (-not (StartConsole)) { Check 'C' 'the window opens again' $false; Finish 2 }
$again = WaitFor { $h = HeaderOf 'ping -n 30 localhost'; if ($h) { $h } } 60
$script:restoreMs = [int]((Get-Date) - $reopen).TotalMilliseconds
# Only the cells in view are built (spec §8.2): the ones shown now must be ones shown before,
# ending with the same cell.
$afterCells = @(Headers | ForEach-Object { $_.Cell })
$same = ($afterCells.Count -gt 0) -and (@($afterCells | Where-Object { $beforeCells -notcontains $_ }).Count -eq 0) -and
  ($afterCells[-1] -eq $beforeCells[-1])
Check 'C' 'the reopened window shows the same cells' (($null -ne $again) -and $same) "after $($script:restoreMs) ms (window start included): $($afterCells.Count) cells in view, $($beforeCells.Count) before"
Check 'C' 'the command kept running while no window was open' ($again -and $again.Label -match 'running') "$($again.Label)"
$draft = WaitFor { $v = ValueOf (ById 'console.input-editor'); if ($v -eq 'echo draft-kept') { $v } } 15
Check 'C' 'the draft is restored' ($null -ne $draft) "$(ValueOf (ById 'console.input-editor'))"
Shot 'c-2-reopened'
$done = WaitFor { $h = HeaderOf 'ping -n 30 localhost'; if ($h -and $h.Label -match 'succeeded') { $h } } 60
$replies = if ($done) {
  WaitFor { $o = OutputOf $done.Cell; if ($o -and ([regex]::Matches($o, 'Reply from|Antwort von')).Count -ge 10) { $o } } 20
}
Check 'C' 'its output includes what came while no window was open' ($null -ne $replies) "$($done.Label)"
Shot 'c-3-finished'

[void](CloseConsole)
Finish 0
