# Out-of-process accessibility check for the Console main window (spec §7.5, Windows).
#
# Starts console.exe, reads its UI Automation tree the way a screen reader does (from another
# process), checks the labelled shell elements, closes the window, and checks that the process
# exits on its own without ever having started a child process (spec §4.5).
# The process is always stopped before the script returns.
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
$process = Start-Process -FilePath $Exe -ArgumentList @('--channel', $Channel) -PassThru
try {
  # 1. The window exists.
  $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
  while ($process.MainWindowHandle -eq [IntPtr]::Zero -and -not $process.HasExited -and (Get-Date) -lt $deadline) {
    Start-Sleep -Milliseconds 200
    $process.Refresh()
  }
  if ($process.HasExited) { Write-Output "FAIL: console.exe exited early with code $($process.ExitCode)"; exit 2 }
  if ($process.MainWindowHandle -eq [IntPtr]::Zero) { Write-Output 'FAIL: no main window appeared'; exit 2 }
  $result.pid = $process.Id
  $result.window_title = $process.MainWindowTitle
  $result.window_seconds = [math]::Round(((Get-Date) - $process.StartTime).TotalSeconds, 2)
  $result.working_set_mb = [math]::Round($process.WorkingSet64 / 1MB, 1)

  # 2. The UI Automation tree. The first query activates AccessKit in the app (WM_GETOBJECT);
  #    GPUI then renders a frame and publishes the full tree, so poll until it is there.
  $window = $AE::FromHandle($process.MainWindowHandle)
  $nodes = New-Object System.Collections.ArrayList
  $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
  do {
    $nodes.Clear()
    Walk $window '<window>' $nodes
    $ids = @($nodes | ForEach-Object { $_.automation_id })
    $missing = @($expected.Keys | Where-Object { $ids -notcontains $_ })
    if ($missing.Count -gt 0) { Start-Sleep -Milliseconds 250 }
  } while ($missing.Count -gt 0 -and (Get-Date) -lt $deadline)

  $result.window = Describe $window $null
  $result.nodes = $nodes
  if ($result.window.name -ne 'Console') { $failures.Add("window name is '$($result.window.name)', expected 'Console'") }
  if ($result.window.control_type -ne 'ControlType.Window') { $failures.Add("window control type is $($result.window.control_type)") }
  foreach ($id in $expected.Keys) {
    $node = $nodes | Where-Object { $_.automation_id -eq $id } | Select-Object -First 1
    if ($null -eq $node) { $failures.Add("no element with AutomationId '$id'"); continue }
    if ($node.control_type -ne $expected[$id].Type) { $failures.Add("$id: control type $($node.control_type), expected $($expected[$id].Type)") }
    if ($node.name -ne $expected[$id].Name) { $failures.Add("$id: name '$($node.name)', expected '$($expected[$id].Name)'") }
  }
  # Structure: the heading is inside the sidebar, the daemon status inside the status bar.
  $parents = @{}
  foreach ($node in $nodes) { $parents[$node.automation_id] = $node.parent }
  if ($parents['console.sidebar.heading'] -ne 'console.sidebar') { $failures.Add("heading parent is '$($parents['console.sidebar.heading'])'") }
  if ($parents['console.status-bar.daemon'] -ne 'console.status-bar') { $failures.Add("daemon status parent is '$($parents['console.status-bar.daemon'])'") }

  # 3. The GUI owns no process (spec §4.5): it has started no child.
  $children = @(Get-CimInstance Win32_Process -Filter "ParentProcessId = $($process.Id)")
  $result.child_processes = @($children | ForEach-Object { $_.Name })
  if ($children.Count -ne 0) { $failures.Add("console.exe started child processes: $($result.child_processes -join ', ')") }

  # 4. Closing the window does nothing but exit.
  [void]$process.CloseMainWindow()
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
