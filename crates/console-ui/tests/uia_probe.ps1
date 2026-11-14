# Out-of-process accessibility probe for the Console main window (spec §7.5, Windows).
#
# It reads the window's UI Automation tree the way a screen reader does: from another process.
#
# The machine may be in use by a person (docs/progress/wp/COMMON.md), so the probe
#   * never starts a program in a new console window: console.exe is started with
#     CreateNoWindow, always with --no-activate (no focus) and, when a second display exists,
#     with --avoid-primary-display;
#   * never activates a window, moves the mouse or sends input. The only message it sends is
#     WM_CLOSE to the window it probes, which is what the close button sends;
#   * never captures the screen: it reads names, types and bounds of the probed window only;
#   * only ever stops the process it started itself, through the handle it got at start, and
#     posts WM_CLOSE only after checking that the window still belongs to the probed process;
#   * runs under whatever execution policy the machine has. If PowerShell refuses to run this
#     file, do not start it another way: that policy belongs to the owner of the machine.
#
# Two modes:
#
# 1. Check (default): start console.exe without a daemon connection, check the labelled shell
#    elements, close the window, and check that the process exits on its own without having
#    started a child process (spec §4.5).
#
#      powershell -NoProfile -File uia_probe.ps1 -Exe <path to console.exe>
#
#    Exit code: 0 = every check passed, 1 = a check failed, 2 = the window never appeared.
#
# 2. Watch (-Attach <pid>): do not start anything. Follow the window of a process that a test
#    driver started and write one line per change of the daemon status and of the toy resource,
#    until the file named by -CloseMarker exists; then close the window and exit. The driver
#    (apps/console/tests/e2e.rs) reads the lines from standard output:
#
#      WINDOW <tab> name <tab> x,y,w,h <tab> foreground=<bool> <tab> primary_display=<bool>
#      STATUS <tab> unix-ms <tab> text
#      TOY    <tab> unix-ms <tab> text
#      FOREGROUND <tab> unix-ms            (only if the window ever becomes the foreground window)
#      CLOSED <tab> unix-ms
#      ERROR  <tab> text
#
#    Exit code: 0 = closed on request, 2 = no window, 3 = timed out (the window is left as it
#    is: the driver owns the process), 4 = the window handle no longer belonged to the process.
#
# Works in Windows PowerShell 5.1 and PowerShell 7. Needs an interactive desktop session.
param(
  [string] $Exe = '',
  [string] $Channel = 'stable',
  [int] $Attach = 0,
  [string] $CloseMarker = '',
  [int] $PollMilliseconds = 15,
  [int] $TimeoutSeconds = 30,
  [string] $JsonOut = ''
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName System.Windows.Forms
$AE = [System.Windows.Automation.AutomationElement]
Add-Type -Namespace ConsoleProbe -Name Native -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true)]
public static extern bool PostMessage(System.IntPtr hWnd, uint msg, System.IntPtr wParam, System.IntPtr lParam);
[DllImport("user32.dll")]
public static extern System.IntPtr GetForegroundWindow();
[DllImport("user32.dll")]
public static extern uint GetWindowThreadProcessId(System.IntPtr hWnd, out uint processId);
'@
$WM_CLOSE = 0x0010
$STATUS_ID = 'console.status-bar.daemon'
$TOY_ID = 'console.content.toy'

# The top-level window that the application itself created: owned by the process and not the
# console window that Windows may attach to a console-subsystem program.
function Find-AppWindow($processId) {
  $byProcess = New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $processId)
  $windows = $AE::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $byProcess)
  foreach ($candidate in $windows) {
    if ($candidate.Current.ClassName -ne 'ConsoleWindowClass') { return $candidate }
  }
  return $null
}

function Is-Foreground($hwnd) { return ([ConsoleProbe.Native]::GetForegroundWindow() -eq $hwnd) }

# Whether the window handle belongs to the process right now. A handle is only a number: after
# its window is gone, the number can name a window of another program. Checked immediately
# before the one message this probe sends.
function Owned-By($hwnd, $processId) {
  $owner = [uint32]0
  [void][ConsoleProbe.Native]::GetWindowThreadProcessId($hwnd, [ref]$owner)
  return ($owner -ne 0 -and $owner -eq [uint32]$processId)
}

# Whether most of the window is on the primary display.
function On-PrimaryDisplay($hwnd) { return [System.Windows.Forms.Screen]::FromHandle($hwnd).Primary }

function Now-Ms { return [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }

# ------------------------------------------------------------------------------------------
# Watch mode
# ------------------------------------------------------------------------------------------
if ($Attach -ne 0) {
  [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
  function Say([string] $line) { [Console]::Out.WriteLine($line); [Console]::Out.Flush() }
  function One-Line([string] $text) { return (($text -replace "`r", '\r') -replace "`n", '\n') -replace "`t", ' ' }
  function Find-ById($root, [string] $id) {
    $byId = New-Object System.Windows.Automation.PropertyCondition($AE::AutomationIdProperty, $id)
    return $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $byId)
  }
  # The name of an element, or $null when the element is not there (any more).
  function Read-Name($element) {
    if ($null -eq $element) { return $null }
    try { return $element.Current.Name } catch { return $null }
  }

  $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
  $window = $null
  while ($null -eq $window -and (Get-Date) -lt $deadline) {
    $window = Find-AppWindow $Attach
    if ($null -eq $window) { Start-Sleep -Milliseconds 100 }
  }
  if ($null -eq $window) { Say "ERROR`tno application window in process $Attach"; exit 2 }
  $hwnd = [IntPtr]$window.Current.NativeWindowHandle
  $r = $window.Current.BoundingRectangle
  Say ("WINDOW`t{0}`t{1},{2},{3},{4}`tforeground={5}`tprimary_display={6}" -f (One-Line $window.Current.Name), [int]$r.X, [int]$r.Y, [int]$r.Width, [int]$r.Height, (Is-Foreground $hwnd), (On-PrimaryDisplay $hwnd))

  # The first query activates AccessKit in the app; GPUI publishes the tree with its next
  # frame, so the elements appear a moment later. An element is looked up again whenever it
  # cannot be read.
  $status = $null; $toy = $null
  $lastStatus = $null; $lastToy = $null
  $saidForeground = $false
  while ((Get-Date) -lt $deadline) {
    if ($CloseMarker -and (Test-Path -LiteralPath $CloseMarker)) {
      if (-not (Owned-By $hwnd $Attach)) { Say "ERROR`tthe window no longer belongs to process $Attach; nothing was closed"; exit 4 }
      [void][ConsoleProbe.Native]::PostMessage($hwnd, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero)
      Say ("CLOSED`t{0}" -f (Now-Ms))
      exit 0
    }
    $name = Read-Name $status
    if ($null -eq $name) { try { $status = Find-ById $window $STATUS_ID } catch { $status = $null }; $name = Read-Name $status }
    if ($null -ne $name -and $name -cne $lastStatus) { $lastStatus = $name; Say ("STATUS`t{0}`t{1}" -f (Now-Ms), (One-Line $name)) }

    $name = Read-Name $toy
    if ($null -eq $name) { try { $toy = Find-ById $window $TOY_ID } catch { $toy = $null }; $name = Read-Name $toy }
    if ($null -ne $name -and $name -cne $lastToy) { $lastToy = $name; Say ("TOY`t{0}`t{1}" -f (Now-Ms), (One-Line $name)) }

    if (-not $saidForeground -and (Is-Foreground $hwnd)) { $saidForeground = $true; Say ("FOREGROUND`t{0}" -f (Now-Ms)) }
    Start-Sleep -Milliseconds $PollMilliseconds
  }
  Say "ERROR`ttimed out after $TimeoutSeconds s"
  exit 3
}

# ------------------------------------------------------------------------------------------
# Check mode
# ------------------------------------------------------------------------------------------
if (-not $Exe) { Write-Output 'FAIL: pass -Exe <path to console.exe>, or -Attach <pid>'; exit 1 }

# AutomationId -> expected UIA control type and name. The ids are console_ui::a11y_id. The
# window is started with --no-daemon, so it says that it is offline and follows no resource.
$expected = [ordered]@{
  'console.sidebar'           = @{ Type = 'ControlType.Group';     Name = 'Sidebar' }
  'console.sidebar.heading'   = @{ Type = 'ControlType.Text';      Name = 'Workspaces' }
  'console.content'           = @{ Type = 'ControlType.Group';     Name = 'Content' }
  'console.content.toy'       = @{ Type = 'ControlType.Text';      Name = 'Toy resource: none' }
  'console.status-bar'        = @{ Type = 'ControlType.StatusBar'; Name = 'Status bar' }
  'console.status-bar.daemon' = @{ Type = 'ControlType.Text';      Name = 'Daemon: offline' }
}

function Describe($element, $parentId) {
  $c = $element.Current
  [ordered]@{
    automation_id = $c.AutomationId
    control_type  = $c.ControlType.ProgrammaticName
    localized     = $c.LocalizedControlType
    name          = $c.Name
    framework     = $c.FrameworkId
    class_name    = $c.ClassName
    parent        = $parentId
    bounds        = ('{0},{1} {2}x{3}' -f $c.BoundingRectangle.X, $c.BoundingRectangle.Y, $c.BoundingRectangle.Width, $c.BoundingRectangle.Height)
  }
}

# Depth-first walk of the control view below $element.
function Walk($element, $parentId, $out) {
  $walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker
  $child = $walker.GetFirstChild($element)
  while ($null -ne $child) {
    $node = Describe $child $parentId
    [void]$out.Add($node)
    Walk $child $node.automation_id $out
    $child = $walker.GetNextSibling($child)
  }
}

$failures = New-Object System.Collections.Generic.List[string]
$result = [ordered]@{ exe = $Exe; channel = $Channel }
# Started without a console window of its own, and the handle is kept: this process object is
# the only thing the probe ever stops.
$start = New-Object System.Diagnostics.ProcessStartInfo
$start.FileName = $Exe
$start.Arguments = "--channel $Channel --no-activate --no-daemon"
# Never on the display the person works on, if there is another one.
if ([System.Windows.Forms.Screen]::AllScreens.Count -gt 1) { $start.Arguments += ' --avoid-primary-display' }
$start.UseShellExecute = $false
$start.CreateNoWindow = $true
$process = [System.Diagnostics.Process]::Start($start)
try {
  # 1. The window exists.
  $window = $null
  $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
  while ($null -eq $window -and -not $process.HasExited -and (Get-Date) -lt $deadline) {
    Start-Sleep -Milliseconds 200
    $window = Find-AppWindow $process.Id
  }
  if ($process.HasExited) { Write-Output "FAIL: console.exe exited early with code $($process.ExitCode)"; exit 2 }
  if ($null -eq $window) { Write-Output 'FAIL: no application window appeared'; exit 2 }
  $hwnd = [IntPtr]$window.Current.NativeWindowHandle
  $result.pid = $process.Id
  $result.window_seconds = [math]::Round(((Get-Date) - $process.StartTime).TotalSeconds, 2)

  # 2. It did not take the focus, and it keeps off the primary display when there is another.
  $result.foreground = (Is-Foreground $hwnd)
  $result.on_primary_display = (On-PrimaryDisplay $hwnd)
  $result.displays = [System.Windows.Forms.Screen]::AllScreens.Count
  if ($result.foreground) { $failures.Add('the window is the foreground window although it was started with --no-activate') }
  if ($result.on_primary_display -and $result.displays -gt 1) { $failures.Add('the window is on the primary display although another display exists') }

  # 3. The UI Automation tree. The first query activates AccessKit in the app (WM_GETOBJECT);
  #    GPUI then renders a frame and publishes the full tree, so poll until it is there.
  $nodes = New-Object System.Collections.ArrayList
  $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
  do {
    $nodes.Clear()
    Walk $window '<window>' $nodes
    $ids = @($nodes | ForEach-Object { $_.automation_id })
    $missing = @($expected.Keys | Where-Object { $ids -notcontains $_ })
    if ($missing.Count -gt 0) { Start-Sleep -Milliseconds 250 }
  } while ($missing.Count -gt 0 -and (Get-Date) -lt $deadline)

  $result.tree_seconds = [math]::Round(((Get-Date) - $process.StartTime).TotalSeconds, 2)
  $process.Refresh()
  $result.working_set_mb = [math]::Round($process.WorkingSet64 / 1MB, 1)
  $result.private_mb = [math]::Round($process.PrivateMemorySize64 / 1MB, 1)
  $result.window = Describe $window $null
  $result.nodes = $nodes
  if ($result.window.name -ne 'Console') { $failures.Add("window name is '$($result.window.name)', expected 'Console'") }
  if ($result.window.control_type -ne 'ControlType.Window') { $failures.Add("window control type is $($result.window.control_type)") }
  foreach ($id in $expected.Keys) {
    $node = $nodes | Where-Object { $_.automation_id -eq $id } | Select-Object -First 1
    if ($null -eq $node) { $failures.Add("no element with AutomationId '$id'"); continue }
    if ($node.control_type -ne $expected[$id].Type) { $failures.Add("${id}: control type $($node.control_type), expected $($expected[$id].Type)") }
    if ($node.name -ne $expected[$id].Name) { $failures.Add("${id}: name '$($node.name)', expected '$($expected[$id].Name)'") }
  }
  # Structure: the heading is inside the sidebar, the toy resource inside the content region,
  # the daemon status inside the status bar.
  $parents = @{}
  foreach ($node in $nodes) { $parents[$node.automation_id] = $node.parent }
  if ($parents['console.sidebar.heading'] -ne 'console.sidebar') { $failures.Add("heading parent is '$($parents['console.sidebar.heading'])'") }
  if ($parents['console.content.toy'] -ne 'console.content') { $failures.Add("toy resource parent is '$($parents['console.content.toy'])'") }
  if ($parents['console.status-bar.daemon'] -ne 'console.status-bar') { $failures.Add("daemon status parent is '$($parents['console.status-bar.daemon'])'") }

  # 4. The GUI owns no process (spec §4.5): started with --no-daemon it has started no child.
  #    conhost.exe is the console host that Windows starts for a console-subsystem program,
  #    not a child of ours. (Read-only query; nothing is done to any process found.)
  $children = @(Get-CimInstance Win32_Process -Filter "ParentProcessId = $($process.Id)" | Where-Object { $_.CreationDate -ge $process.StartTime })
  $result.child_processes = @($children | ForEach-Object { $_.Name })
  $spawned = @($result.child_processes | Where-Object { $_ -ne 'conhost.exe' })
  if ($spawned.Count -ne 0) { $failures.Add("console.exe started child processes: $($spawned -join ', ')") }

  # 5. Closing the window does nothing but exit. WM_CLOSE is what the close button sends.
  if (Is-Foreground $hwnd) { $failures.Add('the window became the foreground window while it was probed') }
  if (Owned-By $hwnd $process.Id) {
    [void][ConsoleProbe.Native]::PostMessage($hwnd, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero)
  } else {
    $failures.Add('the window no longer belongs to the started process; it was not closed')
  }
  $result.exited_after_close = $process.WaitForExit(10000)
  if ($result.exited_after_close) { $result.exit_code = $process.ExitCode } else { $failures.Add('the process did not exit within 10 s of closing its window') }
  if ($result.exited_after_close -and $process.ExitCode -ne 0) { $failures.Add("exit code $($process.ExitCode) after closing the window") }
}
finally {
  # Only the process this script started, through the object it got when it started it.
  if (-not $process.HasExited) { $process.Kill(); $process.WaitForExit(5000) | Out-Null }
}

$result.failures = $failures
$json = $result | ConvertTo-Json -Depth 6
if ($JsonOut) { Set-Content -Path $JsonOut -Value $json -Encoding UTF8 }
Write-Output $json
if ($failures.Count -eq 0) { Write-Output 'PASS: UI Automation tree matches'; exit 0 }
Write-Output "FAIL: $($failures.Count) check(s) failed"
exit 1
