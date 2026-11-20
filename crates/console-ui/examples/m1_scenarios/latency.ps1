# M-02 and M-03 on an EC2 desktop (spec §1.5): the time from a key event to the screen showing
# the character, in Console's input editor (M-02) and in a live cell, a Python prompt (M-03).
#
# Started by integration-tests/tests/scenarios_desktop.rs on an EC2 desktop builder only (it
# opens a window, takes the focus, and types). It never runs on a developer's PC.
#
# Method. The script sends one key with SendInput and reads the clock (QueryPerformanceCounter)
# right before the call. A probe then copies a small rectangle of the *composed desktop*
# (BitBlt from the screen, so DWM's composition is included) in a tight loop and stops at the
# first copy that differs from the rectangle before the key in at least half of the pixels the
# character is known to change (calibrated once per metric by typing the same key and comparing
# the whole region). The sample is the time to that copy. Resolution: one copy, about 0.3-1 ms.
# The caret's blink changes fewer pixels than the threshold and is not mistaken for the glyph.
# After each sample Backspace restores the text and the probe waits for the rectangle to return
# to its baseline. The numbers are INDICATIVE: the builder has no GPU (software rendering), a
# basic display adapter, and its display's refresh rate is recorded with them.
#
# Output: one JSON file, -Out/latency.json (and its own console lines). Exit code 0 when both
# metrics were measured, 1 otherwise, 2 when no window.
# The run's settings come from the environment (the test sets them): M111_EXE, M111_CHANNEL,
# M111_DATA_DIR, M111_OUT, M111_PROFILE, and optionally M111_SAMPLES.
$Exe = $env:M111_EXE; $Channel = $env:M111_CHANNEL; $DataDir = $env:M111_DATA_DIR
$Out = $env:M111_OUT; $BuildProfile = $env:M111_PROFILE
$Samples = if ($env:M111_SAMPLES) { [int]$env:M111_SAMPLES } else { 100 }
if (-not ($Exe -and $Channel -and $DataDir -and $Out -and $BuildProfile)) { [Console]::Out.WriteLine('settings missing'); exit 3 }
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class Probe {
  [DllImport("kernel32.dll")] static extern bool QueryPerformanceCounter(out long c);
  [DllImport("kernel32.dll")] static extern bool QueryPerformanceFrequency(out long f);
  [DllImport("user32.dll")] static extern IntPtr GetDC(IntPtr h);
  [DllImport("user32.dll")] static extern int ReleaseDC(IntPtr h, IntPtr dc);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint dx, uint dy, uint d, UIntPtr e);
  [DllImport("gdi32.dll")] static extern IntPtr CreateCompatibleDC(IntPtr dc);
  [DllImport("gdi32.dll")] static extern IntPtr CreateCompatibleBitmap(IntPtr dc, int w, int h);
  [DllImport("gdi32.dll")] static extern IntPtr SelectObject(IntPtr dc, IntPtr o);
  [DllImport("gdi32.dll")] static extern bool DeleteObject(IntPtr o);
  [DllImport("gdi32.dll")] static extern bool DeleteDC(IntPtr dc);
  [DllImport("gdi32.dll")] static extern bool BitBlt(IntPtr d, int x, int y, int w, int h, IntPtr s, int sx, int sy, uint rop);
  [StructLayout(LayoutKind.Sequential)] struct BIH { public int size; public int w; public int h; public short planes; public short bits; public int comp; public int img; public int xp; public int yp; public int used; public int imp; }
  [DllImport("gdi32.dll")] static extern int GetDIBits(IntPtr dc, IntPtr bmp, uint start, uint lines, byte[] bits, ref BIH bi, uint usage);

  static long freq; static IntPtr screen, mem, bmp, old; static int cw, ch; static byte[] buf;
  public static void Open(int w, int h) {
    QueryPerformanceFrequency(out freq);
    screen = GetDC(IntPtr.Zero); mem = CreateCompatibleDC(screen);
    bmp = CreateCompatibleBitmap(screen, w, h); old = SelectObject(mem, bmp);
    cw = w; ch = h; buf = new byte[w * h * 4];
  }
  public static void Close() { DeleteObject(bmp); DeleteDC(mem); ReleaseDC(IntPtr.Zero, screen); }
  public static byte[] Grab(int x, int y) {
    BitBlt(mem, 0, 0, cw, ch, screen, x, y, 0x00CC0020);
    BIH bi = new BIH(); bi.size = 40; bi.w = cw; bi.h = -ch; bi.planes = 1; bi.bits = 32;
    byte[] data = new byte[cw * ch * 4];
    // GetDIBits needs the bitmap out of every device context.
    SelectObject(mem, old);
    GetDIBits(mem, bmp, 0, (uint)ch, data, ref bi, 0);
    SelectObject(mem, bmp);
    return data;
  }
  public static int Diff(byte[] a, byte[] b) {
    int n = 0;
    for (int i = 0; i < a.Length; i += 4)
      if (a[i] != b[i] || a[i + 1] != b[i + 1] || a[i + 2] != b[i + 2]) n++;
    return n;
  }
  public static double Now() { long c; QueryPerformanceCounter(out c); return c * 1000.0 / freq; }
  public static void Key(byte vk, bool down) { keybd_event(vk, 0, down ? 0u : 2u, UIntPtr.Zero); }
  // Presses `vk`, then copies (x, y) until at least `need` pixels differ from `baseline`.
  // Returns milliseconds, or -1 after `timeout` ms.
  public static double Sample(byte vk, int x, int y, byte[] baseline, int need, double timeout) {
    double t0 = Now();
    Key(vk, true); Key(vk, false);
    while (true) {
      byte[] now = Grab(x, y);
      double t = Now();
      if (Diff(now, baseline) >= need) return t - t0;
      if (t - t0 > timeout) return -1;
    }
  }
}
'@

$AE = [System.Windows.Automation.AutomationElement]
$Scope = [System.Windows.Automation.TreeScope]
New-Item -ItemType Directory -Force -Path $Out | Out-Null
$script:proc = $null
$script:win = $null

function Log([string] $text) { [Console]::Out.WriteLine($text) }
function WaitFor([scriptblock] $condition, [int] $seconds) {
  $deadline = (Get-Date).AddSeconds($seconds)
  while ((Get-Date) -lt $deadline) {
    try { $value = & $condition; if ($value) { return $value } } catch { }
    Start-Sleep -Milliseconds 100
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
function Front { [void][Probe]::SetForegroundWindow([IntPtr]$script:win.Current.NativeWindowHandle); Start-Sleep -Milliseconds 100 }
function TypeText([string] $text) {
  Add-Type -AssemblyName System.Windows.Forms
  Front
  $escaped = [regex]::Replace($text, '[+^%~(){}\[\]]', { param($m) '{' + $m.Value + '}' })
  [System.Windows.Forms.SendKeys]::SendWait($escaped)
  Start-Sleep -Milliseconds 150
}
function Keys([string] $keys) {
  Add-Type -AssemblyName System.Windows.Forms
  Front
  [System.Windows.Forms.SendKeys]::SendWait($keys)
  Start-Sleep -Milliseconds 150
}

# console.exe is started through the desktop's shell (see apps/console/tests/scenarios.ps1).
function StartConsole {
  $launcher = Join-Path $Out 'launch.cmd'
  $line = 'start "" "' + $Exe + '" --channel ' + $Channel + ' --data-dir "' + $DataDir + '"'
  $cache = if ($env:CONSOLE_DEV_CACHE) { 'set "CONSOLE_DEV_CACHE=' + $env:CONSOLE_DEV_CACHE + '"' + "`r`n" } else { '' }
  [IO.File]::WriteAllText($launcher, "@echo off`r`n$cache$line`r`n")
  $before = @(Get-Process -Name console -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
  Start-Process -FilePath explorer.exe -ArgumentList ('"' + $launcher + '"')
  $script:proc = WaitFor {
    Get-Process -Name console -ErrorAction SilentlyContinue |
      Where-Object { $before -notcontains $_.Id -and $_.Path -eq $Exe } | Select-Object -First 1
  } 60
  if ($null -eq $script:proc) { return $false }
  $pid_ = New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $script:proc.Id)
  $script:win = WaitFor { $AE::RootElement.FindFirst($Scope::Children, $pid_) } 60
  return $null -ne $script:win
}
function CloseConsole {
  if ($null -eq $script:proc -or $script:proc.HasExited) { return }
  [void][Probe]::PostMessage([IntPtr]$script:win.Current.NativeWindowHandle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
  if (-not $script:proc.WaitForExit(20000)) { Stop-Process -Id $script:proc.Id -Force }
}

$W = 120; $H = 40   # the probe rectangle, in pixels

# Calibrates and measures one metric. `$rect` is where the character appears (left, top of the
# probe rectangle); `$vk` the key (0x4D = M, a wide glyph); `$settle` waits between samples.
function MeasureKey([string] $name, [int] $x, [int] $y, [int] $vk) {
  Front
  [Probe]::Open($W, $H)
  $empty = [Probe]::Grab($x, $y)
  # Calibration: how many pixels does the character change (the median of five tries)?
  $counts = @()
  for ($i = 0; $i -lt 5; $i++) {
    [Probe]::Key($vk, $true); [Probe]::Key($vk, $false)
    Start-Sleep -Milliseconds 400
    $with = [Probe]::Grab($x, $y)
    $counts += [Probe]::Diff($with, $empty)
    [Probe]::Key(0x08, $true); [Probe]::Key(0x08, $false)
    Start-Sleep -Milliseconds 400
  }
  $glyph = ($counts | Sort-Object)[2]
  $need = [Math]::Max(8, [int]($glyph / 2))
  Log "$name calibration: glyph changes $glyph pixels (counts $($counts -join ',')); threshold $need"
  if ($glyph -lt 16) { [Probe]::Close(); return $null }
  $ms = New-Object System.Collections.ArrayList
  $lost = 0
  for ($i = 0; $i -lt ($Samples + 10); $i++) {
    $empty = [Probe]::Grab($x, $y)
    $t = [Probe]::Sample($vk, $x, $y, $empty, $need, 500)
    if ($t -lt 0) { $lost++ } elseif ($i -ge 10) { [void]$ms.Add($t) }
    Start-Sleep -Milliseconds 120
    [Probe]::Key(0x08, $true); [Probe]::Key(0x08, $false)
    Start-Sleep -Milliseconds 300
  }
  [Probe]::Close()
  $sorted = @($ms | Sort-Object)
  function Pct($p) { if ($sorted.Count -eq 0) { return $null }; $sorted[[Math]::Max(0, [int][Math]::Ceiling($p * $sorted.Count / 100) - 1)] }
  return [pscustomobject]@{
    metric = $name; samples = $sorted.Count; lost = $lost; glyph_pixels = $glyph; threshold_pixels = $need
    p50_ms = (Pct 50); p95_ms = (Pct 95); p99_ms = (Pct 99); min_ms = $sorted[0]; max_ms = $sorted[-1]
    all_ms = $sorted
  }
}

$code = 0
if (-not (StartConsole)) { Log 'no window'; exit 2 }
$header = WaitFor {
  $h = ById 'console.pane.header'
  if ($h -and $h.Current.Name -match 'pwsh|powershell' -and $h.Current.Name -notmatch 'starting|failed|ending|ended|lost') { $h.Current.Name }
} 180
if ($null -eq $header) { Log 'no kernel'; CloseConsole; exit 1 }
[void](WaitFor { EditorFocused } 20)
Start-Sleep -Seconds 2

# M-02: the input editor (no daemon involved).
$editor = ById 'console.input-editor'
$r = $editor.Current.BoundingRectangle
$m02 = MeasureKey 'M-02' ([int]($r.X + 24)) ([int]($r.Y + 2)) 0x4D
Log "M-02: $($m02 | ConvertTo-Json -Compress -Depth 3)"

# M-03: a live cell, the prompt of Python.
Front
TypeText 'python'
Keys '{ENTER}'
$screen = WaitFor {
  $all = $script:win.FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
  foreach ($e in $all) { if ($e.Current.AutomationId -match '^console\.run\.[0-9a-f-]+\.screen$' -and (ValueOf $e) -match '>>>') { return $e } }
} 60
$m03 = $null
if ($null -ne $screen) {
  Start-Sleep -Seconds 1
  $s = $screen.Current.BoundingRectangle
  # The prompt is on the first rows of a fresh screen; the probe starts after the 4-column prompt.
  $m03 = MeasureKey 'M-03' ([int]($s.X + 40)) ([int]($s.Y + 2)) 0x4D
  Log "M-03: $($m03 | ConvertTo-Json -Compress -Depth 3)"
} else { Log 'python did not show its prompt' }
CloseConsole

$video = Get-CimInstance Win32_VideoController | Select-Object -First 1
$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
$os = Get-CimInstance Win32_OperatingSystem
$summary = [pscustomobject]@{
  label = 'indicative: EC2 desktop, software rendering, no GPU'
  hardware = "$($cpu.Name.Trim()), $($cpu.NumberOfLogicalProcessors) logical cores"
  os = "$($os.Caption) $($os.Version)"
  display = "$($video.Name) $($video.CurrentHorizontalResolution)x$($video.CurrentVerticalResolution)"
  refresh_hz = $video.CurrentRefreshRate
  build_profile = $BuildProfile
  method = 'SendInput key -> tight BitBlt loop of the composed desktop until the glyph is visible; see the script header'
  m02 = $m02
  m03 = $m03
}
[IO.File]::WriteAllText((Join-Path $Out 'latency.json'), ($summary | ConvertTo-Json -Depth 5))
if ($null -eq $m02 -or $null -eq $m03) { exit 1 }
exit 0
