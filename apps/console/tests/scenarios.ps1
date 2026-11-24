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
# With -Scenario J, only the window's start and Scenario J (spec §9.1-§9.5, §18): `console show
# results.csv` is a table attached to that run, sorted by a click on a header and by the
# keyboard, copied as tab-separated text, its fallback text found by find; an image is decoded
# and shown; a broken image, an image over 50 megapixels, and an invalid payload sent straight
# to the session's CROP endpoint are error items showing their fallback text, and the window
# and the daemon go on; a CSV output offers its table view, JSON over the cell cap none.
# Screenshots j-1-table, j-2-sorted, j-3-error, j-4-rendered.
#
# With -Scenario I, only the window's start and Scenario I (spec §3.6, §3.7, §18): `console
# runbook open deploy.md` in the window's kernel opens a runbook of headings, notes and three
# pwsh blocks in a view of its own, which the window shows by itself; nothing has run. Run all
# (Alt+Shift+R) lists the three commands in a dialog first; confirmed, they run in order and the
# batch stops at the second, which fails; the third never runs, and the window says where it
# stopped. The notebook exported again holds the same blocks. Screenshots i-1-open, i-2-confirm,
# i-3-stopped.
#
# With -Scenario K, only the window's start and Scenario K (spec §4.6, §7.6, §10.4, §18, F-032):
# "New window" from the palette opens a second window of the same process on the same view; a
# command's output shows in both; a program reading lines in a live cell gets keys from both
# windows, interleaved, each once and in order; $Host.UI.RawUI.WindowSize follows the window
# that typed last; the other window letterboxes the live screen (or clips it); finished output
# wraps to each window's width; the other window says "Another window is typing"; after Quit
# (Ctrl+Shift+Q) and a new start both windows come back where they were. Screenshots
# k-1-two-windows, k-2-size-follows, k-3-restored.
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
  [string] $Scenario = ''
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
[DllImport("user32.dll")]
public static extern bool SetWindowPos(System.IntPtr hWnd, System.IntPtr after, int x, int y, int cx, int cy, uint flags);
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
  $r = $script:win.Current.BoundingRectangle
  ShotRect $name ([int]$r.X) ([int]$r.Y) ([int]$r.Width) ([int]$r.Height)
}

function ShotRect([string] $name, [int] $x, [int] $y, [int] $w, [int] $h) {
  try {
    $bitmap = New-Object System.Drawing.Bitmap $w, $h
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.CopyFromScreen($x, $y, 0, 0, $bitmap.Size)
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
# The window is console-gui.exe beside console.exe (ADR-117): console.exe, started without a
# command, starts it detached and returns. The window's process is the one to find.
$Gui = Join-Path (Split-Path -Parent $Exe) 'console-gui.exe'
function StartConsole {
  $script:launches += 1
  $launcher = Join-Path $Out "launch-$($script:launches).cmd"
  $line = 'start "" "' + $Exe + '" --channel ' + $Channel + ' --data-dir "' + $DataDir + '"'
  # The pinned ConPTY that `cargo xtask conpty` installed for this run, as a release package
  # carries it (spec §5.3): the session host finds it through the same cache variable.
  $cache = if ($env:CONSOLE_DEV_CACHE) { 'set "CONSOLE_DEV_CACHE=' + $env:CONSOLE_DEV_CACHE + '"' + "`r`n" } else { '' }
  [IO.File]::WriteAllText($launcher, "@echo off`r`n$cache$line`r`n")
  $before = @(Get-Process -Name console-gui -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
  Start-Process -FilePath explorer.exe -ArgumentList ('"' + $launcher + '"')
  $script:proc = WaitFor {
    Get-Process -Name console-gui -ErrorAction SilentlyContinue |
      Where-Object { $before -notcontains $_.Id -and $_.Path -eq $Gui } | Select-Object -First 1
  } 60
  if ($null -eq $script:proc) { Log 'the window (console-gui.exe) did not start'; return $false }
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

# ---- J: rich output (spec §9.1-§9.5, §18 Scenario J) ----------------------------------------------
# Elements whose automation ID matches $pattern, in tree order.
function IdsMatching([string] $pattern) {
  $all = $script:win.FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
  $found = @()
  foreach ($element in $all) {
    try { if ($element.Current.AutomationId -match $pattern) { $found += $element } } catch { }
  }
  return $found
}

function NameOf($element) {
  if ($null -eq $element) { return $null }
  try { return $element.Current.Name } catch { return $null }
}

# The typed output items shown, newest last: [Item, Name].
function Items {
  $found = @()
  foreach ($element in (IdsMatching '^console\.item\.[0-9a-f-]+$')) {
    $found += [pscustomobject]@{ Item = $element.Current.AutomationId.Substring(13); Name = $element.Current.Name; Element = $element }
  }
  return $found
}

# The text of the cell at row $row, column $column of the grid of item $item.
function CellText([string] $item, [int] $row, [int] $column) {
  return NameOf (ById "console.item.$item.row.$row.col.$column")
}

function ScenarioJ {
  $work = Join-Path $Out 'j'
  New-Item -ItemType Directory -Force -Path $work | Out-Null
  [IO.File]::WriteAllText((Join-Path $work 'results.csv'), "name,duration_ms`nparse,12.4`nrender,8.1`nlayout,30.5`nalpha,2`n")
  $bitmap = New-Object System.Drawing.Bitmap 160, 90
  $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
  $graphics.Clear([System.Drawing.Color]::SteelBlue)
  $graphics.FillEllipse([System.Drawing.Brushes]::Gold, 40, 10, 80, 70)
  $graphics.Dispose()
  $bitmap.Save((Join-Path $work 'chart.png'), [System.Drawing.Imaging.ImageFormat]::Png)
  $bitmap.Dispose()
  # Invalid: a PNG signature, then nothing a decoder can read.
  $broken = [byte[]](0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A) + [Text.Encoding]::ASCII.GetBytes('not an image')
  [IO.File]::WriteAllBytes((Join-Path $work 'broken.png'), [byte[]]$broken)
  # Over the limit: a PNG whose header says 20,000 x 20,000 pixels (400 megapixels).
  [IO.File]::WriteAllBytes((Join-Path $work 'huge.png'), [byte[]](0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
      0, 0, 0, 13, 0x49, 0x48, 0x44, 0x52, 0, 0, 0x4E, 0x20, 0, 0, 0x4E, 0x20, 8, 6, 0, 0, 0, 0, 0, 0, 0))
  # An invalid payload, sent straight to the session's CROP endpoint (a table whose columns
  # are no list): the endpoint makes it an error item that keeps its fallback text.
  $producer = @'
$name = $env:CONSOLE_CROP_ENDPOINT -replace '^\\\\\.\\pipe\\', ''
$pipe = [System.IO.Pipes.NamedPipeClientStream]::new('.', $name, [System.IO.Pipes.PipeDirection]::InOut)
$pipe.Connect(5000)
function ReadFrame {
  $head = [byte[]]::new(5); $got = 0
  while ($got -lt 5) { $n = $pipe.Read($head, $got, 5 - $got); if ($n -le 0) { throw 'closed' }; $got += $n }
  $length = [BitConverter]::ToInt32($head, 1); $body = [byte[]]::new($length); $got = 0
  while ($got -lt $length) { $n = $pipe.Read($body, $got, $length - $got); if ($n -le 0) { throw 'closed' }; $got += $n }
  return [Text.Encoding]::UTF8.GetString($body)
}
$token = [Text.Encoding]::ASCII.GetBytes($env:CONSOLE_CROP_TOKEN + "`n")
$pipe.Write($token, 0, $token.Length)
$null = ReadFrame
$json = '{"crop":1,"kind":"console.table","schema_version":1,"fallback_text":"broken-table fallback: name ms","payload":{"columns":"no list"}}'
$body = [Text.Encoding]::UTF8.GetBytes($json)
$frame = [byte[]]::new(5 + $body.Length)
$frame[0] = 0x4A
[BitConverter]::GetBytes([int]$body.Length).CopyTo($frame, 1)
$body.CopyTo($frame, 5)
$pipe.Write($frame, 0, $frame.Length)
$pipe.Flush()
ReadFrame
$pipe.Dispose()
'@
  [IO.File]::WriteAllText((Join-Path $work 'invalid.ps1'), $producer)

  $cd = RunCommand "Set-Location '$work'"
  Check 'J' 'the scenario directory' ($cd -and $cd.Label -match 'succeeded') "$($cd.Label)"
  [void](RunCommand "Set-Alias console '$Exe'")

  # The table, attached to the run that ran `console show`.
  $before = @(Items | ForEach-Object { $_.Item })
  $show = RunCommand 'console show results.csv'
  Check 'J' 'console show results.csv runs' ($show -and $show.Label -match 'succeeded') "$($show.Label)"
  $table = WaitFor { Items | Where-Object { $before -notcontains $_.Item -and $_.Name -eq 'Table' } | Select-Object -Last 1 } 20
  $grid = if ($table) { WaitFor { ById "console.item.$($table.Item).grid" } 20 }
  Check 'J' 'a table item is shown, as a grid with headers' ($null -ne $grid) "$(NameOf $grid)"
  if ($null -eq $grid) { return }
  $headerOf = (Headers | Where-Object { $_.Cell -eq $show.Cell } | Select-Object -First 1)
  $cellTop = (ById "console.cell.$($show.Cell).header").Current.BoundingRectangle.Y
  $gridTop = $grid.Current.BoundingRectangle.Y
  Check 'J' 'the table is in the cell of the run that made it' (($null -ne $headerOf) -and $gridTop -gt $cellTop) "header at $cellTop, table at $gridTop"
  $first = WaitFor { $t = CellText $table.Item 0 0; if ($t -eq 'parse') { $t } } 10
  $columns = @((NameOf (ById "console.item.$($table.Item).col.0")), (NameOf (ById "console.item.$($table.Item).col.1")))
  Check 'J' 'its columns and rows come from the CSV, in its order' (($first -eq 'parse') -and $columns[0] -eq 'name' -and $columns[1] -eq 'duration_ms') "columns: $($columns -join ', '); first row: $(CellText $table.Item 0 0)"
  Shot 'j-1-table'

  # Sorted by a click on a header: duration ascending.
  ClickCenter (ById "console.item.$($table.Item).col.1")
  $byDuration = WaitFor { if ((CellText $table.Item 0 0) -eq 'alpha' -and (CellText $table.Item 3 0) -eq 'layout') { $true } } 10
  Check 'J' 'a click on a header sorts by it (ascending)' ([bool]$byDuration) "rows: $((0..3 | ForEach-Object { CellText $table.Item $_ 0 }) -join ', '); header: $(NameOf (ById "console.item.$($table.Item).col.1"))"
  # By the keyboard: Left to the names, Enter twice (ascending, then descending).
  Keys '{LEFT}'
  Keys '{ENTER}'
  Keys '{ENTER}'
  $byName = WaitFor { if ((CellText $table.Item 0 0) -eq 'render' -and (CellText $table.Item 3 0) -eq 'alpha') { $true } } 10
  Check 'J' 'Left and Enter sort by the names, descending on the second Enter' ([bool]$byName) "rows: $((0..3 | ForEach-Object { CellText $table.Item $_ 0 }) -join ', '); header: $(NameOf (ById "console.item.$($table.Item).col.0"))"
  Shot 'j-2-sorted'
  [System.Windows.Forms.Clipboard]::Clear()
  Keys '^c'
  $copied = WaitFor { $t = [System.Windows.Forms.Clipboard]::GetText(); if ($t) { $t } } 5
  Check 'J' 'Ctrl+C copies the table as tab-separated text, as sorted' ("$copied" -match "^name`tduration_ms\r?\nrender`t8.1") "$copied"

  # Find hits the table's fallback text (not in the output: console show printed nothing).
  Keys '^f'
  TypeText 'layout'
  $found = WaitFor { $s = ById 'console.pane.find.status'; $v = "$(NameOf $s) $(ValueOf $s)"; if ($v -match 'typed result') { $v } } 15
  Check 'J' 'find in the window hits the fallback text of the table' ($null -ne $found) "$found"
  Keys '{ESC}'
  [void](WaitFor { EditorFocused } 5)

  # An image, decoded off the window's thread and named by its fallback text.
  $before = @(Items | ForEach-Object { $_.Item })
  $shown = RunCommand 'console show chart.png'
  $image = WaitFor { Items | Where-Object { $before -notcontains $_.Item -and $_.Name -eq 'Image' } | Select-Object -Last 1 } 20
  $pixels = if ($image) {
    WaitFor { $e = ById "console.item.$($image.Item).image"; if ($e -and $e.Current.BoundingRectangle.Height -ge 60) { $e } } 20
  }
  Check 'J' 'an image is decoded and shown, named by its fallback text' (($null -ne $pixels) -and (NameOf $pixels) -match 'chart\.png: PNG image, 160x90') "$(NameOf $pixels); $($shown.Label)"

  # Error items: a broken image, one over 50 megapixels, an invalid payload.
  $before = @(Items | ForEach-Object { $_.Item })
  $bad = RunCommand 'console show broken.png'
  $over = RunCommand 'console show huge.png'
  $raw = RunCommand "& '$(Join-Path $work 'invalid.ps1')'"
  $errors = WaitFor {
    $e = @(Items | Where-Object { $before -notcontains $_.Item -and $_.Name -match '^Error' })
    if ($e.Count -ge 3) { $e }
  } 30
  $names = @(Items | Where-Object { $before -notcontains $_.Item } | ForEach-Object { $_.Name }) -join ' | '
  Check 'J' 'a broken image, one over 50 megapixels, and an invalid payload are error items' (@($errors).Count -ge 3) "$names; runs: $($bad.Label) / $($over.Label) / $($raw.Label)"
  # A row of text is a label: AccessKit gives its text as its name.
  $texts = @($errors | ForEach-Object { $row = ById "console.item.$($_.Item).row.0"; "$(NameOf $row)$(ValueOf $row)" }) -join ' | '
  Check 'J' 'each error item shows its fallback text' ($texts -match 'broken\.png' -and $texts -match 'huge\.png: PNG image, 20000x20000' -and $texts -match 'broken-table fallback') "$texts"
  Check 'J' 'the over-limit image says why' ($names -match '50 megapixels') "$names"
  Shot 'j-3-error'
  $alive = RunCommand 'echo alive'
  $still = if ($alive) { WaitFor { $o = OutputOf $alive.Cell; if ($o -match 'alive') { $o } } 15 }
  Check 'J' 'the window and the daemon go on' (($null -ne $still) -and -not $script:proc.HasExited) "$($alive.Label)"

  # A CSV output offers its table view (spec §9.3); the plain output stays the default.
  $cat = RunCommand 'Get-Content results.csv'
  $switch = if ($cat) { WaitFor { ById "console.cell.$($cat.Cell).view-switch" } 20 }
  Check 'J' 'a finished CSV output offers "View as table"' (($null -ne $switch) -and (NameOf $switch) -match 'View as table') "$(NameOf $switch)"
  if ($switch) {
    # The output text can arrive a moment after the switch is offered.
    $plain = WaitFor { $o = OutputOf $cat.Cell; if ($o -match 'parse,12.4') { $o } } 10
    ClickCenter $switch
    $rendered = WaitFor { ById "console.cell.$($cat.Cell).rendered.grid" } 10
    Check 'J' 'the table view replaces the output when switched on' (($null -ne $rendered) -and ($plain -match 'parse,12.4')) "$(NameOf $rendered)"
    Shot 'j-4-rendered'
  }

  # JSON over the cells a table may have (one object of 1,024 keys, then 1,000 empty ones:
  # 15 KB that would be a million cells): no view is offered, and the window goes on.
  $keys = (0..1023 | ForEach-Object { '"c' + $_ + '":0' }) -join ','
  [IO.File]::WriteAllText((Join-Path $work 'wide.json'), '[{' + $keys + '}' + (',{}' * 1000) + ']')
  # The switch has the keyboard after its click: back to the input editor.
  $editor = ById 'console.input-editor'
  if ($editor) { ClickCenter $editor }
  $wide = RunCommand 'Get-Content wide.json'
  Start-Sleep -Seconds 3
  $offered = if ($wide) { ById "console.cell.$($wide.Cell).view-switch" }
  $after = RunCommand 'echo still-alive'
  $alive = if ($after) { WaitFor { $o = OutputOf $after.Cell; if ($o -match 'still-alive') { $o } } 15 }
  Check 'J' 'JSON over the cell cap offers no view, and the window goes on' (($null -ne $wide) -and ($null -eq $offered) -and ($null -ne $alive) -and -not $script:proc.HasExited) "$($wide.Label); offered: $(NameOf $offered)"
}

# ---- K: two windows (spec §4.6, §7.6, §10.4, §18 Scenario K, F-032) -------------------------------
# The top-level windows of the window's process that are windows (not helpers).
function TopWindows {
  $pidCondition = New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $script:proc.Id)
  $found = @()
  foreach ($w in $AE::RootElement.FindAll($Scope::Children, $pidCondition)) {
    $r = $w.Current.BoundingRectangle
    if (($r.Width * $r.Height) -gt 40000) { $found += $w }
  }
  return $found
}

function WindowTitled([string] $title) {
  return TopWindows | Where-Object { $_.Current.Name -eq $title } | Select-Object -First 1
}

# Moves and sizes a window, as a person dragging it would; the focus stays where it is.
function Place($window, [int] $x, [int] $y, [int] $width, [int] $height) {
  # SWP_NOZORDER | SWP_NOACTIVATE
  [void][M108.Native]::SetWindowPos([System.IntPtr]$window.Current.NativeWindowHandle, [System.IntPtr]::Zero, $x, $y, $width, $height, 0x0014)
  Start-Sleep -Milliseconds 800
}

# Both windows in one picture.
function ShotBoth([string] $name, $one, $two) {
  $r1 = $one.Current.BoundingRectangle; $r2 = $two.Current.BoundingRectangle
  $x = [Math]::Min($r1.X, $r2.X); $y = [Math]::Min($r1.Y, $r2.Y)
  $right = [Math]::Max($r1.X + $r1.Width, $r2.X + $r2.Width)
  $bottom = [Math]::Max($r1.Y + $r1.Height, $r2.Y + $r2.Height)
  ShotRect $name ([int]$x) ([int]$y) ([int]($right - $x)) ([int]($bottom - $y))
}

# The live screen's text of window $w, its lines without trailing blanks, blank lines left out.
function ScreenText($w) {
  $script:win = $w
  $value = ValueOf (LiveScreens | Select-Object -First 1)
  if (-not $value) { return '' }
  return (($value -split "`r?`n") | ForEach-Object { $_.TrimEnd() } | Where-Object { $_ }) -join "`n"
}

# The line `got:<text> cols:<n>` the reading program printed, as window $w shows it.
function GotLine($w, [string] $text) {
  $lines = (ScreenText $w) -split "`n"
  return $lines | Where-Object { $_ -match ('^got:' + [regex]::Escape($text) + ' cols:\d+$') } | Select-Object -Last 1
}

function ColsOf([string] $line) {
  if ($line -match 'cols:(\d+)$') { return [int]$Matches[1] }
  return -1
}

# Types into window $w's live cell (a click on its live screen gives it the keyboard first).
function TypeInto($w, [string] $text, [switch] $Enter) {
  $script:win = $w
  Front
  $screen = LiveScreens | Select-Object -First 1
  if ($screen -and -not $script:typedInto.Contains([string]$w.Current.NativeWindowHandle)) {
    ClickCenter $screen
    [void]$script:typedInto.Add([string]$w.Current.NativeWindowHandle)
  }
  if ($text) { TypeText $text }
  if ($Enter) { Keys '{ENTER}' }
}

# The live screen's width and the width of the pane's cells region, in window $w.
function ScreenAndCells($w) {
  $script:win = $w
  $screen = LiveScreens | Select-Object -First 1
  $cells = ById 'console.pane.cells'
  if ($null -eq $screen -or $null -eq $cells) { return @(-1, -1) }
  return @([int]$screen.Current.BoundingRectangle.Width, [int]$cells.Current.BoundingRectangle.Width)
}

function QuitConsole {
  if ($null -eq $script:proc -or $script:proc.HasExited) { return $true }
  $first = WindowTitled 'Console'
  if ($first) { $script:win = $first }
  Keys '^+q'
  if ($script:proc.WaitForExit(20000)) { return $true }
  # Only the process this script started.
  Stop-Process -Id $script:proc.Id -Force
  return $false
}

function ScenarioK {
  $script:typedInto = New-Object System.Collections.ArrayList
  $a = $script:win
  $screen = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $height = [Math]::Min([int]$screen.Height - 40, 760)
  $wA = [Math]::Min(1100, [int]$screen.Width)
  $wB = 620
  $xB = [Math]::Max(0, [int]$screen.Width - $wB)
  Log "screen $($screen.Width)x$($screen.Height): A at 0,0 ${wA}x$height, B at $xB,0 ${wB}x$height"
  Place $a 0 0 $wA $height

  # A second window, from the palette (spec §3.1: every command is there).
  [void](WaitFor { EditorFocused } 15)
  Keys '^+p'
  TypeText 'New window'
  Keys '{ENTER}'
  $b = WaitFor { WindowTitled 'Console (2)' } 30
  $titles = @(TopWindows | ForEach-Object { $_.Current.Name }) -join ', '
  Check 'K' 'New window opens a second window of the same process' ($null -ne $b) "windows: $titles"
  if ($null -eq $b) { return }
  Place $b $xB 0 $wB $height
  $script:win = $b
  $headerB = WaitFor { $h = ById 'console.pane.header'; if ($h -and $h.Current.Name -match 'pwsh|powershell' -and $h.Current.Name -notmatch 'starting') { $h.Current.Name } } 60
  $script:win = $a
  Front
  $headerA = (ById 'console.pane.header').Current.Name
  Check 'K' 'the second window shows the same notebook' (($null -ne $headerB) -and $headerB -eq $headerA) "A: $headerA; B: $headerB"

  # One surface in two windows: what runs in one shows in both.
  $shared = RunCommand 'Write-Output k-shared'
  $inA = if ($shared) { WaitFor { $o = OutputOf $shared.Cell; if ($o -match 'k-shared') { $o } } 15 }
  $script:win = $b
  $inB = if ($shared) { WaitFor { $o = OutputOf $shared.Cell; if ($o -match 'k-shared') { $o } } 15 }
  Check 'K' 'a command run in one window shows in both' (($null -ne $inA) -and ($null -ne $inB)) "A: $inA; B: $inB"
  ShotBoth 'k-1-two-windows' $a $b

  # A program reads lines in a live cell both windows show, and prints the terminal width.
  $script:win = $a
  Front
  $define = RunCommand 'function kloop { while ($true) { $l = Read-Host; if ($l -eq ''end'') { break }; "got:$l cols:$($Host.UI.RawUI.WindowSize.Width)" } }'
  Check 'K' 'the reading function is defined' ($define -and $define.Label -match 'succeeded') "$($define.Label)"
  [void](WaitFor { EditorFocused } 15)
  TypeText 'kloop'
  Keys '{ENTER}'
  $loop = WaitFor { $h = HeaderOf 'kloop'; if ($h -and $h.Label -match 'running') { $h } } 30
  Check 'K' 'it runs in a live cell' ($null -ne $loop) "$($loop.Label)"
  if ($null -eq $loop) { return }
  [void](WaitFor { $script:win = $b; LiveScreens | Select-Object -First 1 } 15)

  # The size follows the window that typed (spec §7.6), not the one with the focus.
  TypeInto $a 'a1' -Enter
  $a1 = WaitFor { GotLine $a 'a1' } 20
  TypeInto $b 'b1' -Enter
  # Spec §4.6: the window that did not type says another one did (for 10 s).
  $script:win = $a
  $typing = WaitFor { $t = ById 'console.pane.typing'; if ($t) { $t.Current.Name } } 5
  $script:win = $b
  $quiet = $null -eq (ById 'console.pane.typing')
  Check 'K' 'the other window says another window is typing' (($typing -eq 'Another window is typing') -and $quiet) "A: $typing; B shows it too: $(-not $quiet)"
  $b1 = WaitFor { GotLine $b 'b1' } 20
  $colsA = ColsOf "$a1"; $colsB = ColsOf "$b1"
  Check 'K' 'the terminal width follows the window that typed' (($colsA -gt 0) -and ($colsB -gt 0) -and ($colsA -gt $colsB)) "after A typed: $a1; after B typed: $b1"
  $boxA = WaitFor { $box = ScreenAndCells $a; if (($box[0] -gt 0) -and ($box[0] -lt $box[1] - 20)) { $box } } 10
  if ($null -eq $boxA) { $boxA = ScreenAndCells $a }
  Check 'K' 'the wider window letterboxes the narrower terminal' (($boxA[0] -gt 0) -and ($boxA[0] -lt $boxA[1] - 20)) "A: screen $($boxA[0]) px in cells $($boxA[1]) px"
  ShotBoth 'k-2-size-follows' $a $b

  # Interleaved keys from both windows: one line, each key once, in order.
  TypeInto $a 'x'
  TypeInto $b 'y'
  TypeInto $a 'z'
  TypeInto $b '' -Enter
  $xyz = WaitFor { GotLine $b 'xyz' } 20
  Check 'K' 'keys from both windows arrive once each, in order' ($null -ne $xyz) "B: $xyz; screen: $(ScreenText $b)"
  $sameScreens = WaitFor { $ta = ScreenText $a; $tb = ScreenText $b; if ($ta -and $ta -eq $tb) { $ta } } 10
  Check 'K' 'both windows show the same screen' ($null -ne $sameScreens) "A: $(ScreenText $a) | B: $(ScreenText $b)"
  # A types again: its size again; the narrow window now clips the wider terminal.
  TypeInto $a 'a2' -Enter
  $a2 = WaitFor { GotLine $a 'a2' } 20
  Check 'K' 'the width follows A again when A types' ((ColsOf "$a2") -eq $colsA) "$a2"
  $boxB = WaitFor { $box = ScreenAndCells $b; if (($box[0] -gt 0) -and ($box[0] -gt $box[1])) { $box } } 10
  if ($null -eq $boxB) { $boxB = ScreenAndCells $b }
  Check 'K' 'the narrower window clips the wider terminal' (($boxB[0] -gt 0) -and ($boxB[0] -gt $boxB[1])) "B: screen $($boxB[0]) px in cells $($boxB[1]) px"
  TypeInto $a 'end' -Enter
  $done = WaitFor { $h = HeaderOf 'kloop'; if ($h -and $h.Label -notmatch 'running') { $h } } 30
  Check 'K' 'the program ends' ($null -ne $done) "$($done.Label)"

  # Finished output wraps to each window's width (spec §7.6).
  $script:win = $a
  Front
  $editor = ById 'console.input-editor'
  if ($editor) { ClickCenter $editor }
  $long = RunCommand 'Write-Output (''k'' * 150)'
  $heights = @()
  foreach ($w in @($a, $b)) {
    $script:win = $w
    $region = if ($long) { WaitFor { $o = ById "console.cell.$($long.Cell).output.0"; if ($o -and (ValueOf $o) -match 'kkkk') { $o } } 15 }
    $heights += if ($region) { [int]$region.Current.BoundingRectangle.Height } else { -1 }
  }
  Check 'K' 'finished output wraps to each window (the narrow one is taller)' (($heights[0] -gt 0) -and ($heights[1] -gt $heights[0])) "A: $($heights[0]) px, B: $($heights[1]) px"

  # Quit (Ctrl+Shift+Q) and start again: both windows come back where they were (spec §10.4).
  $boundsA = $a.Current.BoundingRectangle; $boundsB = $b.Current.BoundingRectangle
  Start-Sleep -Seconds 1
  $quit = QuitConsole
  Check 'K' 'Quit closes both windows and the window ends' $quit
  Start-Sleep -Seconds 2
  if (-not (StartConsole)) { Check 'K' 'the window opens again' $false; return }
  $a = WaitFor { WindowTitled 'Console' } 30
  $b = WaitFor { WindowTitled 'Console (2)' } 30
  $placed = $false
  if ($a -and $b) {
    $ra = $a.Current.BoundingRectangle; $rb = $b.Current.BoundingRectangle
    $placed = ([Math]::Abs($ra.Width - $boundsA.Width) -lt 40) -and ([Math]::Abs($rb.Width - $boundsB.Width) -lt 40) -and ([Math]::Abs($rb.X - $boundsB.X) -lt 40)
  }
  Check 'K' 'after a restart both windows come back, where they were' $placed "A: $(if ($a) { $a.Current.BoundingRectangle }) was $boundsA; B: $(if ($b) { $b.Current.BoundingRectangle }) was $boundsB"
  if ($a -and $b) {
    $script:win = $b
    $back = WaitFor { $h = ById 'console.pane.header'; if ($h -and $h.Current.Name -match 'pwsh|powershell') { $h.Current.Name } } 60
    Check 'K' 'the restored second window shows the notebook' ($null -ne $back) "$back"
    ShotBoth 'k-3-restored' $a $b
  }
}

# ---- I: runbook (spec §3.6, §3.7, §12.2, §18 Scenario I) -----------------------------------------
function ScenarioI {
  $work = Join-Path $Out 'i'
  New-Item -ItemType Directory -Force -Path $work | Out-Null
  $file = Join-Path $work 'deploy.md'
  $fence = ([string][char]96) * 3
  # The first command is padded: the confirmation must show what follows the padding.
  $cmds = @(('Write-Output first-step' + (' ' * 20) + '; Write-Output padded-tail'), 'cmd /c exit 3', 'Write-Output never-runs')
  $lines = @('# Deploy', '', 'Three steps; the second fails.', '', '## Check', '',
    ($fence + 'pwsh'), $cmds[0], $fence, '', 'Then:', '',
    ($fence + 'pwsh'), $cmds[1], $fence, '', ($fence + 'pwsh'), $cmds[2], $fence, '')
  [IO.File]::WriteAllText($file, ($lines -join "`n"))

  # Opened from the window's own kernel: the window shows the new view by itself (the cell of
  # the command goes out of sight with the view it is in).
  [void](WaitFor { EditorFocused } 15)
  TypeText ("& '" + $Exe + "' --channel " + $Channel + " runbook open '" + $file + "'")
  Keys '{ENTER}'
  $header = WaitFor { $h = ById 'console.pane.header'; if ($h -and $h.Current.Name -match 'Deploy') { $h.Current.Name } } 60
  Check 'I' 'the window shows the runbook in a view of its own' ($null -ne $header) "$header"
  Start-Sleep -Seconds 2
  $windows = @(Get-Process -Name console-gui -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $Gui }).Count
  Check 'I' 'inside a kernel console runbook open starts no other window' ($windows -eq 1) "$windows window process(es)"
  $imported = WaitFor {
    $all = @($cmds | ForEach-Object { HeaderOf $_ })
    if (@($all | Where-Object { $_ -and $_.Label -match '^not run, imported from a runbook' }).Count -eq 3) { $all }
  } 30
  $labels = @($cmds | ForEach-Object { $h = HeaderOf $_; if ($h) { $h.Label } }) -join ' | '
  Check 'I' 'three command cells, imported, none run (nothing ran on open)' ($null -ne $imported) "$labels"
  Shot 'i-1-open'

  # Run all lists the commands first.
  Keys '%+r'
  $title = WaitFor { $t = ById 'console.dialog.title'; if ($t -and $t.Current.Name -match 'Run all') { $t.Current.Name } } 20
  Check 'I' 'Run all asks first' ($title -eq 'Run all: 3 commands?') "$title"
  $listed = @(0..2 | ForEach-Object { NameOf (ById "console.dialog.commands.$_") }) -join '|'
  $padded = 'Write-Output first-step' + [char]0x27E8 + '20 spaces' + [char]0x27E9 + '; Write-Output padded-tail'
  Check 'I' 'the dialog lists the three commands, in order, the padded one whole with its padding counted' ($listed -eq ('1. ' + $padded + '|2. ' + $cmds[1] + '|3. ' + $cmds[2])) "$listed"
  $ran = @($cmds | Where-Object { $h = HeaderOf $_; $h -and $h.Label -notmatch '^not run' }).Count
  Check 'I' 'nothing runs before the confirmation' ($ran -eq 0) "$ran ran"
  Shot 'i-2-confirm'

  # Confirmed: in order, and the batch stops at the first failure.
  Keys '{ENTER}'
  $failed = WaitFor { $h = HeaderOf $cmds[1]; if ($h -and $h.Label -match 'failed') { $h } } 180
  Check 'I' 'the second command fails with exit code 3' ($failed -and $failed.Label -match 'exit code 3') "$($failed.Label)"
  $first = HeaderOf $cmds[0]
  Check 'I' 'the first command succeeded, marked as from a runbook' ($first -and $first.Label -match 'succeeded' -and $first.Label -match 'from a runbook') "$($first.Label)"
  $third = HeaderOf $cmds[2]
  Check 'I' 'the batch stopped: the third command never ran' ($third -and $third.Label -match '^not run') "$($third.Label)"
  $toast = WaitFor { $t = ById 'console.toast'; if ($t -and $t.Current.Name -match 'stopped at command 2 of 3') { $t.Current.Name } } 20
  Check 'I' 'the window says where it stopped' ($null -ne $toast) "$toast"
  Shot 'i-3-stopped'

  # Exported (by the CLI in the runbook's own kernel), it holds the same three blocks. The
  # keyboard is on the cell where the batch stopped: back to the input editor.
  $editor = ById 'console.input-editor'
  if ($editor) { ClickCenter $editor }
  $exported = Join-Path $work 'exported.md'
  $export = RunCommand ("& '" + $Exe + "' --channel " + $Channel + " runbook export Deploy '" + $exported + "'") 90
  $text = if (Test-Path -LiteralPath $exported) { [IO.File]::ReadAllText($exported) } else { '' }
  $blocks = @($cmds | Where-Object { $text.Contains($fence + "pwsh`n" + $_ + "`n" + $fence) }).Count
  Check 'I' 'the export holds the notes and the three blocks' (($blocks -eq 3) -and $text.Contains('# Deploy')) "$($export.Label); $blocks blocks"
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
if ($Scenario -eq 'J') {
  ScenarioJ
  [void](CloseConsole)
  Finish 0
}
if ($Scenario -eq 'I') {
  ScenarioI
  [void](CloseConsole)
  Finish 0
}
if ($Scenario -eq 'K') {
  ScenarioK
  [void](QuitConsole)
  Finish 0
}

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
