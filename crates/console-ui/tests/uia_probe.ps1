# Out-of-process accessibility check for the Console main window (spec §7.5, Windows).
#
# Starts console.exe, reads its UI Automation tree the way a screen reader does (from another
# process), checks the labelled shell elements, closes the window, and checks that the process
# exits on its own without ever having started a child process (spec §4.5).
# The process is always stopped before the script returns.
#
# console.exe is still a console-subsystem program (the GUI-subsystem switch is a later
# milestone), so Windows gives it a console window and a conhost.exe child. That window is
# attributed to the same process id and is what `Process.MainWindowHandle` returns, so the
# probe finds the GPUI window by window class instead and ignores conhost.exe as a child.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File crates/console-ui/tests/uia_probe.ps1 -Exe <path to console.exe>
#
# Works in Windows PowerShell 5.1 and PowerShell 7. Needs an interactive desktop session.
# Exit code: 0 = every check passed, 1 = a check failed, 2 = the window never appeared.
param(
  [Parameter(Mandatory = $true)] [string] $Exe,
  [string] $Channel = 'stable',
  [int] $TimeoutSeconds = 30,
  [string] $JsonOut = ''
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$AE = [System.Windows.Automation.AutomationElement]
Add-Type -Namespace ConsoleProbe -Name Native -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true)]
public static extern bool PostMessage(System.IntPtr hWnd, uint msg, System.IntPtr wParam, System.IntPtr lParam);
'@
$WM_CLOSE = 0x0010

# AutomationId -> expected UIA control type and name. The ids are console_ui::a11y_id.
$expected = [ordered]@{
  'console.sidebar'           = @{ Type = 'ControlType.Group';     Name = 'Sidebar' }
  'console.sidebar.heading'   = @{ Type = 'ControlType.Text';      Name = 'Workspaces' }
  'console.content'           = @{ Type = 'ControlType.Group';     Name = 'Content' }
  'console.status-bar'        = @{ Type = 'ControlType.StatusBar'; Name = 'Status bar' }
  'console.status-bar.daemon' = @{ Type = 'ControlType.Text';      Name = 'Daemon: disconnected' }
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

# The top-level window that the application itself created: owned by the process and not the
# console window that Windows attaches to a console-subsystem program.
function Find-AppWindow($processId) {
  $byProcess = New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $processId)
  $windows = $AE::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $byProcess)
  foreach ($candidate in $windows) {
    if ($candidate.Current.ClassName -ne 'ConsoleWindowClass') { return $candidate }
  }
  return $null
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
$process = Start-Process -FilePath $Exe -ArgumentList @('--channel', $Channel) -PassThru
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

  # 2. The UI Automation tree. The first query activates AccessKit in the app (WM_GETOBJECT);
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
  # Structure: the heading is inside the sidebar, the daemon status inside the status bar.
  $parents = @{}
  foreach ($node in $nodes) { $parents[$node.automation_id] = $node.parent }
  if ($parents['console.sidebar.heading'] -ne 'console.sidebar') { $failures.Add("heading parent is '$($parents['console.sidebar.heading'])'") }
  if ($parents['console.status-bar.daemon'] -ne 'console.status-bar') { $failures.Add("daemon status parent is '$($parents['console.status-bar.daemon'])'") }

  # 3. The GUI owns no process (spec §4.5): it has started no child. conhost.exe is the
  #    console host that Windows starts for a console-subsystem program, not a child of ours.
  $children = @(Get-CimInstance Win32_Process -Filter "ParentProcessId = $($process.Id)")
  $result.child_processes = @($children | ForEach-Object { $_.Name })
  $spawned = @($result.child_processes | Where-Object { $_ -ne 'conhost.exe' })
  if ($spawned.Count -ne 0) { $failures.Add("console.exe started child processes: $($spawned -join ', ')") }

  # 4. Closing the window does nothing but exit. WM_CLOSE is what the close button sends.
  [void][ConsoleProbe.Native]::PostMessage($hwnd, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero)
  $result.exited_after_close = $process.WaitForExit(10000)
  if ($result.exited_after_close) { $result.exit_code = $process.ExitCode } else { $failures.Add('the process did not exit within 10 s of closing its window') }
  if ($result.exited_after_close -and $process.ExitCode -ne 0) { $failures.Add("exit code $($process.ExitCode) after closing the window") }
}
finally {
  if (-not $process.HasExited) { Stop-Process -Id $process.Id -Force; $process.WaitForExit(5000) | Out-Null }
}

$result.failures = $failures
$json = $result | ConvertTo-Json -Depth 6
if ($JsonOut) { Set-Content -Path $JsonOut -Value $json -Encoding UTF8 }
Write-Output $json
if ($failures.Count -eq 0) { Write-Output 'PASS: UI Automation tree matches'; exit 0 }
Write-Output "FAIL: $($failures.Count) check(s) failed"
exit 1
