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
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class Probe {
  [DllImport("kernel32.dll")] static extern bool QueryPerformanceCounter(out long c);
  [DllImport("kernel32.dll")] static extern bool QueryPerformanceFrequency(out long f);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint dx, uint dy, uint d, UIntPtr e);
  static long freq; static int cw, ch;
  static System.Drawing.Bitmap gb; static System.Drawing.Graphics gg;
  public static void Open(int w, int h) {
    QueryPerformanceFrequency(out freq);
    gb = new System.Drawing.Bitmap(w, h, System.Drawing.Imaging.PixelFormat.Format32bppArgb);
    gg = System.Drawing.Graphics.FromImage(gb);
    cw = w; ch = h;
  }
  public static void Close() { gg.Dispose(); gb.Dispose(); }
  // Copies the rectangle at (x, y) of the composed desktop.
  public static byte[] Grab(int x, int y) {
    gg.CopyFromScreen(x, y, 0, 0, new System.Drawing.Size(cw, ch));
    System.Drawing.Imaging.BitmapData bd = gb.LockBits(new System.Drawing.Rectangle(0, 0, cw, ch),
      System.Drawing.Imaging.ImageLockMode.ReadOnly, System.Drawing.Imaging.PixelFormat.Format32bppArgb);
    byte[] data = new byte[cw * ch * 4];
    Marshal.Copy(bd.Scan0, data, 0, data.Length);
    gb.UnlockBits(bd);
    return data;
  }  // {count, minx, miny, maxx, maxy} of the pixels that differ.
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
  [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
  public static long Foreground() { return GetForegroundWindow().ToInt64(); }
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
# The window is console-gui.exe beside console.exe (ADR-117): console.exe, started without a
# command, starts it detached and returns. The window's process is the one to find.
$Gui = Join-Path (Split-Path -Parent $Exe) 'console-gui.exe'
function StartConsole {
  $launcher = Join-Path $Out 'launch.cmd'
  $line = 'start "" "' + $Exe + '" --channel ' + $Channel + ' --data-dir "' + $DataDir + '"'
  $cache = if ($env:CONSOLE_DEV_CACHE) { 'set "CONSOLE_DEV_CACHE=' + $env:CONSOLE_DEV_CACHE + '"' + "`r`n" } else { '' }
  [IO.File]::WriteAllText($launcher, "@echo off`r`n$cache$line`r`n")
  $before = @(Get-Process -Name console-gui -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
  Start-Process -FilePath explorer.exe -ArgumentList ('"' + $launcher + '"')
  $script:proc = WaitFor {
    Get-Process -Name console-gui -ErrorAction SilentlyContinue |
      Where-Object { $before -notcontains $_.Id -and $_.Path -eq $Gui } | Select-Object -First 1
  } 60
  if ($null -eq $script:proc) { return $false }
  $pid_ = New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $script:proc.Id)
  $script:win = WaitFor { $AE::RootElement.FindFirst($Scope::Children, $pid_) } 60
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
  [void][Probe]::PostMessage([IntPtr]$script:win.Current.NativeWindowHandle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
  if (-not $script:proc.WaitForExit(20000)) { Stop-Process -Id $script:proc.Id -Force }
}

$W = 120; $H = 40   # the probe rectangle, in pixels

# Calibrates and measures one metric. (cx, cy, cw, ch) is the area where the character may
# appear (the editor row, or the live screen); `$vk` the key (0x4D = M, a wide glyph).
# Calibration types the key five times, finds the box of pixels it changes, and measures on that
# box alone (a few hundred pixels per copy keeps the copy short).
function MeasureKey([string] $name, [int] $cx, [int] $cy, [int] $cw, [int] $ch, [int] $vk) {
  Front
  [Probe]::Open($cw, $ch)
  $counts = @()
  $box = $null
  for ($i = 0; $i -lt 5; $i++) {
    $empty = [Probe]::Grab($cx, $cy)
    [Probe]::Key($vk, $true); [Probe]::Key($vk, $false)
    Start-Sleep -Milliseconds 500
    $with = [Probe]::Grab($cx, $cy)
    $b = [Probe]::DiffBox($with, $empty, $cw)   # count, minx, miny, maxx, maxy
    $counts += $b[0]
    if ($b[0] -gt 0) {
      if ($null -eq $box) { $box = @($b[1], $b[2], $b[3], $b[4]) }
      else { $box = @([Math]::Min($box[0], $b[1]), [Math]::Min($box[1], $b[2]), [Math]::Max($box[2], $b[3]), [Math]::Max($box[3], $b[4])) }
    }
    if ($i -eq 0) { $first = ValueOf (ById 'console.input-editor') }
    [Probe]::Key(0x08, $true); [Probe]::Key(0x08, $false)
    Start-Sleep -Milliseconds 500
  }
  [Probe]::Close()
  $glyph = ($counts | Sort-Object)[2]
  Log "$name calibration in ($cx, $cy, ${cw}x${ch}): glyph changes $glyph pixels (counts $($counts -join ',')), box $($box -join ','); editor text after the first key [$first]"
  if ($glyph -lt 16 -or $null -eq $box) { return $null }
  $px = [Math]::Max(0, $box[0] - 4); $py = [Math]::Max(0, $box[1] - 4)
  $pw = [Math]::Max(16, $box[2] - $box[0] + 9); $ph = [Math]::Max(16, $box[3] - $box[1] + 9)
  $x = $cx + $px; $y = $cy + $py
  $need = [Math]::Max(8, [int]($glyph / 2))
  [Probe]::Open($pw, $ph)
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
    probe = "${pw}x${ph} at ($x, $y)"
    p50_ms = (Pct 50); p95_ms = (Pct 95); p99_ms = (Pct 99); min_ms = $sorted[0]; max_ms = $sorted[-1]
    all_ms = $sorted
  }
}

$code = 0
if (-not (StartConsole)) { Log 'no window'; exit 2 }
$header = WaitFor {
  ResolveWindow
  $h = ById 'console.pane.header'
  if ($h -and $h.Current.Name -match 'pwsh|powershell' -and $h.Current.Name -notmatch 'starting|failed|ending|ended|lost') { $h.Current.Name }
} 420
if ($null -eq $header) {
  Log 'no kernel'
  Log ("pane header: " + (ById 'console.pane.header').Current.Name)
  foreach ($w in $AE::RootElement.FindAll($Scope::Children, (New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $script:proc.Id)))) { Log ("window: $($w.Current.Name) $($w.Current.BoundingRectangle)") }
  foreach ($e in $script:win.FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | Select-Object -First 25) { Log ("element: $($e.Current.AutomationId) | $($e.Current.Name)") }
  Get-ChildItem -Path $DataDir -Recurse -File -Include '*.log' -ErrorAction SilentlyContinue | ForEach-Object {
    Log "---- $($_.FullName)"; Get-Content -Path $_.FullName -Tail 40 | ForEach-Object { Log $_ }
  }
  CloseConsole; exit 1
}
[void](WaitFor { EditorFocused } 20)
Start-Sleep -Seconds 2

# M-02: the input editor (no daemon involved).
$editor = ById 'console.input-editor'
$r = $editor.Current.BoundingRectangle
$m02 = MeasureKey 'M-02' ([int]$r.X) ([int]$r.Y) ([int][Math]::Min($r.Width, 700)) 40 0x4D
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
  $m03 = MeasureKey 'M-03' ([int]$s.X) ([int]$s.Y) ([int][Math]::Min($s.Width, 700)) ([int][Math]::Min($s.Height, 240)) 0x4D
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
