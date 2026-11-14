# Real-run measurements for the terminal grid element (WP M1-05; spec §2.4 M-04 and M-07).
#
# Runs grid_demo.exe four times and always stops it before returning:
#   bench 80x24, bench 200x60 : frame times, printed by the demo itself (RESULT lines)
#   idle  80x24, idle  200x60 : CPU over 5 s and memory, sampled here from outside the process;
#                               the demo counts its own repaints
# With -Screenshot, the client area of the idle 80x24 window is saved as a PNG. The picture is
# taken with PrintWindow, which asks the window itself for its content: nothing else that is on
# the screen can end up in it, whatever covers the window.
#
# -Display N opens the windows on the N-th display, and -Focus no keeps them from taking the
# keyboard focus, so that a run does not interrupt whoever is using the machine.
#
#   pwsh -NoProfile -File crates/console-ui/examples/grid_demo_measure.ps1 -Exe <grid_demo.exe> [-Screenshot <png>] [-Baseline <console.exe>] [-Display 1 -Focus no]
#
# The window is found with EnumWindows, not UI Automation: a UI Automation client would switch
# accessibility on in the app and make it draw a frame, which would spoil the idle measurement.
# Works in Windows PowerShell 5.1 and PowerShell 7. Needs an interactive desktop session.
param(
  [Parameter(Mandatory = $true)] [string] $Exe,
  [string] $Screenshot = '',
  [int] $Frames = 600,
  [double] $FontSize = 13,
  [int] $IdleSeconds = 8,
  [int] $Display = -1,
  [ValidateSet('yes', 'no')] [string] $Focus = 'yes',
  # Optional: another GPUI executable (console.exe) whose idle CPU is measured for comparison.
  [string] $Baseline = ''
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Text;
namespace GridDemo {
  public static class Native {
    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumWindowsProc callback, IntPtr lParam);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint processId);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr hWnd, StringBuilder name, int max);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hWnd);
    [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr hWnd, out RECT rect);
    // Flags 3 = PW_CLIENTONLY | PW_RENDERFULLCONTENT: the client area, as the compositor has it.
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hWnd, IntPtr hdc, uint flags);

    // The visible top-level window of the process that is not its console window.
    public static IntPtr FindAppWindow(uint processId) {
      IntPtr found = IntPtr.Zero;
      EnumWindows((hWnd, lParam) => {
        uint owner;
        GetWindowThreadProcessId(hWnd, out owner);
        if (owner != processId || !IsWindowVisible(hWnd)) return true;
        var name = new StringBuilder(256);
        GetClassName(hWnd, name, name.Capacity);
        if (name.ToString() == "ConsoleWindowClass") return true;
        found = hWnd;
        return false;
      }, IntPtr.Zero);
      return found;
    }

    // Size of the client area: width, height.
    public static int[] ClientSize(IntPtr hWnd) {
      RECT rect;
      GetClientRect(hWnd, out rect);
      return new int[] { rect.Right - rect.Left, rect.Bottom - rect.Top };
    }
  }
}
'@

function Start-Demo([string[]] $Arguments, [string] $OutFile) {
  $Arguments += @('--focus', $Focus)
  if ($Display -ge 0) { $Arguments += @('--display', $Display) }
  $process = Start-Process -FilePath $Exe -ArgumentList $Arguments -PassThru -RedirectStandardOutput $OutFile
  # Reading the handle now keeps the exit code readable after the process has gone.
  $null = $process.Handle
  $process
}

function Stop-Demo($Process) {
  if ($null -ne $Process -and -not $Process.HasExited) {
    Stop-Process -Id $Process.Id -Force
    $Process.WaitForExit(5000) | Out-Null
  }
}

function Read-Results([string] $OutFile) {
  @(Get-Content -Path $OutFile -ErrorAction SilentlyContinue | Where-Object { $_ -like 'RESULT*' })
}

function Invoke-Bench([int] $Cols, [int] $Rows) {
  $out = [System.IO.Path]::GetTempFileName()
  $arguments = @('--mode', 'bench', '--cols', $Cols, '--rows', $Rows, '--frames', $Frames, '--font-size', $FontSize)
  $process = Start-Demo $arguments $out
  $peak = 0
  try {
    $deadline = (Get-Date).AddSeconds(120)
    while (-not $process.HasExited -and (Get-Date) -lt $deadline) {
      Start-Sleep -Milliseconds 200
      $process.Refresh()
      if (-not $process.HasExited) { $peak = [math]::Max($peak, $process.WorkingSet64) }
    }
    if (-not $process.HasExited) { Write-Output "FAIL: bench ${Cols}x${Rows} did not finish in 120 s" }
  }
  finally { Stop-Demo $process }
  Read-Results $out
  Write-Output ("MEASURED bench {0}x{1} peak_working_set_mb={2:N1} exit_code={3}" -f $Cols, $Rows, ($peak / 1MB), $process.ExitCode)
  Remove-Item -Path $out -ErrorAction SilentlyContinue
}

function Invoke-Idle([int] $Cols, [int] $Rows, [string] $ScreenshotPath) {
  $out = [System.IO.Path]::GetTempFileName()
  $arguments = @('--mode', 'idle', '--cols', $Cols, '--rows', $Rows, '--seconds', $IdleSeconds, '--font-size', $FontSize)
  $process = Start-Demo $arguments $out
  try {
    # The demo watches itself from 1 s to 1 s + IdleSeconds after start; sample inside that.
    Start-Sleep -Milliseconds 2500
    $process.Refresh()
    $cpuBefore = $process.TotalProcessorTime
    $clock = [System.Diagnostics.Stopwatch]::StartNew()
    Start-Sleep -Seconds 5
    $process.Refresh()
    $cpuAfter = $process.TotalProcessorTime
    $elapsed = $clock.Elapsed.TotalSeconds
    $cpuPercent = 100 * ($cpuAfter - $cpuBefore).TotalSeconds / $elapsed
    Write-Output ("MEASURED idle {0}x{1} cpu_percent_of_one_core={2:N3} over_seconds={3:N2} cpu_ms={4:N1} working_set_mb={5:N1} private_mb={6:N1}" -f `
        $Cols, $Rows, $cpuPercent, $elapsed, ($cpuAfter - $cpuBefore).TotalMilliseconds, ($process.WorkingSet64 / 1MB), ($process.PrivateMemorySize64 / 1MB))

    if ($ScreenshotPath) {
      $hwnd = [GridDemo.Native]::FindAppWindow([uint32]$process.Id)
      if ($hwnd -eq [IntPtr]::Zero) { Write-Output 'FAIL: no window to take a screenshot of' }
      else {
        $area = [GridDemo.Native]::ClientSize($hwnd)
        $bitmap = New-Object System.Drawing.Bitmap($area[0], $area[1])
        $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
        $hdc = $graphics.GetHdc()
        $printed = [GridDemo.Native]::PrintWindow($hwnd, $hdc, 3)
        $graphics.ReleaseHdc($hdc)
        if ($printed) { $bitmap.Save($ScreenshotPath, [System.Drawing.Imaging.ImageFormat]::Png) }
        $graphics.Dispose(); $bitmap.Dispose()
        if ($printed) { Write-Output ("MEASURED screenshot {0} {1}x{2} px, {3:N0} bytes" -f $ScreenshotPath, $area[0], $area[1], (Get-Item $ScreenshotPath).Length) }
        else { Write-Output 'FAIL: PrintWindow could not read the window' }
      }
    }
    if (-not $process.WaitForExit(($IdleSeconds + 10) * 1000)) { Write-Output "FAIL: idle ${Cols}x${Rows} did not quit by itself" }
  }
  finally { Stop-Demo $process }
  Read-Results $out
  Remove-Item -Path $out -ErrorAction SilentlyContinue
}

# Idle CPU of another GPUI program (the Console placeholder shell, which has no terminal grid),
# measured the same way: what an idle GPUI window costs on this machine by itself.
function Invoke-Baseline {
  $process = Start-Process -FilePath $Baseline -PassThru
  try {
    Start-Sleep -Milliseconds 2500
    $process.Refresh()
    $cpuBefore = $process.TotalProcessorTime
    $clock = [System.Diagnostics.Stopwatch]::StartNew()
    Start-Sleep -Seconds 5
    $process.Refresh()
    $cpuAfter = $process.TotalProcessorTime
    $cpuPercent = 100 * ($cpuAfter - $cpuBefore).TotalSeconds / $clock.Elapsed.TotalSeconds
    Write-Output ("MEASURED baseline {0} idle cpu_percent_of_one_core={1:N3} cpu_ms={2:N1} working_set_mb={3:N1}" -f `
        [System.IO.Path]::GetFileName($Baseline), $cpuPercent, ($cpuAfter - $cpuBefore).TotalMilliseconds, ($process.WorkingSet64 / 1MB))
  }
  finally { Stop-Demo $process }
}

# The machine is shared with other builds; the load of the whole machine is a condition of
# every number below.
function Write-Load([string] $When) {
  $load = (Get-CimInstance Win32_Processor | Measure-Object -Property LoadPercentage -Average).Average
  Write-Output ("CONDITIONS machine_cpu_load_percent={0:N0} ({1})" -f $load, $When)
}

$video = Get-CimInstance Win32_VideoController | Select-Object -First 1
Write-Output ("CONDITIONS gpu=`"{0}`" resolution={1}x{2} refresh_hz={3} os=`"{4}`" cpu=`"{5}`"" -f `
    $video.Name, $video.CurrentHorizontalResolution, $video.CurrentVerticalResolution, $video.CurrentRefreshRate, `
    (Get-CimInstance Win32_OperatingSystem).Caption, ((Get-CimInstance Win32_Processor).Name).Trim())

Write-Load 'before bench 80x24'
Invoke-Bench 80 24
Write-Load 'before bench 200x60'
Invoke-Bench 200 60
Write-Load 'before idle'
Invoke-Idle 80 24 $Screenshot
Invoke-Idle 200 60 ''
if ($Baseline) { Invoke-Baseline }

$left = @(Get-Process -Name ([System.IO.Path]::GetFileNameWithoutExtension($Exe)) -ErrorAction SilentlyContinue)
Write-Output "MEASURED processes_left_running=$($left.Count)"
