# Temporary probe (removed before the work package ends): the console-runner check of the Windows bake.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$system = "$env:SystemRoot\System32"
$cargoBin = 'C:\rust\cargo\bin'
# The probe runs on an image without the developer cache; check C:\console in its place.
$devCache = 'C:\console'
$inputMethods = @(@('de-DE', '0407:00000407'), @('pl-PL', '0415:00000415'), @('sv-SE', '041D:0000041D'), @('ja-JP', '0411:{03B5835F-F03C-411B-9CE2-AA23E1171E36}{A76C93D9-5523-4E90-AAFA-4DB112F9AC76}'), @('zh-Hans-CN', '0804:{81D4E9C9-1D3B-41BC-9E6C-4B40BF79E35E}{FA550B04-5AD7-411F-A5AC-CA038EC515D7}'), @('ko-KR', '0412:{A028AE76-01B1-46C2-99C4-ACD9858AE02F}{B5FE1F02-D5F2-4445-9C03-C568F23C99A1}'))
function Invoke-Native([string]$File, [string[]]$Arguments) {
  $ErrorActionPreference = 'Continue'
  $global:LASTEXITCODE = 1
  & $File @Arguments 2>&1 | ForEach-Object { if ($_ -is [System.Management.Automation.ErrorRecord]) { $_.Exception.Message } else { "$_" } }
  if ($LASTEXITCODE -ne 0) { throw "$File exited with $LASTEXITCODE" }
}
function Remove-Tree([string]$Path) {
  # cmd's rmdir deletes junctions and symbolic links without entering them. A run owns what it
  # made and can lock SYSTEM out of it. What rmdir leaves behind is taken back directory by
  # directory, from the top down: each real directory gets Administrators as owner (takeown,
  # this directory only) and an explicit, non-inherited full-control entry for SYSTEM (icacls,
  # this directory only), which lets rmdir list it and delete the files in it whatever their
  # own permissions say. A junction or directory symbolic link in it is never entered: the
  # link object itself gets the same owner and entry (icacls /l acts on the link, not its
  # target; the recursive modes of takeown and icacls follow junctions), because removing a
  # directory entry needs rights on the entry itself; rmdir then deletes it as a link. What
  # these programs print on standard error is expected and must not end the caller (Windows
  # PowerShell makes redirected standard error a terminating error under 'Stop').
  $ErrorActionPreference = 'Continue'
  & "$system\cmd.exe" /d /c rmdir /s /q $Path 2>&1 | ForEach-Object { "  > $_" }
  if (-not (Test-Path -LiteralPath $Path)) { return }
  $queue = New-Object 'System.Collections.Generic.Queue[string]'
  $queue.Enqueue($Path)
  $taken = 0
  while ($queue.Count -gt 0 -and $taken -lt 1000) {
    $dir = $queue.Dequeue()
    "  walk: $dir"
    $taken++
    & "$system\takeown.exe" /f $dir /a 2>&1 | ForEach-Object { "  > $_" }
    & "$system\icacls.exe" $dir /grant '*S-1-5-18:F' /c /q 2>&1 | ForEach-Object { "  > $_" }
    foreach ($entry in @(Get-ChildItem -LiteralPath $dir -Force -Directory -ErrorAction SilentlyContinue)) {
      if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        & "$system\icacls.exe" $entry.FullName /setowner '*S-1-5-32-544' /l /c /q 2>&1 | ForEach-Object { "  > $_" }
        & "$system\icacls.exe" $entry.FullName /grant '*S-1-5-18:F' /l /c /q 2>&1 | ForEach-Object { "  > $_" }
      } else {
        $queue.Enqueue($entry.FullName)
      }
    }
  }
  & "$system\cmd.exe" /d /c rmdir /s /q $Path 2>&1 | ForEach-Object { "  > $_" }
  if (Test-Path -LiteralPath $Path) { Write-Output "warning: $Path could not be deleted" }
}
function Open-RunFile([string]$Path) {
  # SYSTEM reads only files it made itself, through a handle opened before the runner can touch
  # them and kept open: console-runner may read, write, and append them (R,W), but not delete,
  # rename, re-permission, or own them, and while the handle is open (no delete sharing) nobody
  # can delete or rename them. Every read goes to this file, whatever happens to its name.
  New-Item -ItemType File -Path $Path | Out-Null
  & "$system\icacls.exe" $Path /inheritance:r /grant:r '*S-1-5-18:F' '*S-1-5-32-544:F' 'console-runner:(R,W)' | Out-Null
  if ($LASTEXITCODE -ne 0) { throw "icacls $Path exited with $LASTEXITCODE" }
  return New-Object System.IO.FileStream($Path, 'Open', 'Read', 'ReadWrite', 1)
}
function Read-RunFile([System.IO.FileStream]$Stream, [long]$From) {
  # The bytes from $From to the file's current end.
  $length = $Stream.Length
  if ($length -le $From) { return ,(New-Object byte[] 0) }
  $buffer = New-Object byte[] ($length - $From)
  $null = $Stream.Seek($From, 'Begin')
  $read = [Math]::Max(0, $Stream.Read($buffer, 0, $buffer.Length))
  if ($read -lt $buffer.Length) { [Array]::Resize([ref]$buffer, $read) }
  return ,$buffer
}
function New-Password {
  # 24 bytes from the system's cryptographic random generator in Base64, plus one character of
  # each class the password policy asks for. Made on the builder; never printed, logged,
  # written to a file, or sent anywhere.
  $bytes = New-Object byte[] 24
  $rng = New-Object System.Security.Cryptography.RNGCryptoServiceProvider
  $rng.GetBytes($bytes)
  $rng.Dispose()
  return [Convert]::ToBase64String($bytes) + 'aA1!'
}
$sid = (Get-LocalUser -Name 'console-runner').SID.Value
Write-Output '== console-runner check (password task, run level Limited, like every run): identity, the user settings of the image, and what a run may not do'
$checkDir = 'C:\r\check'
$canary = 'C:\console\canary'
Remove-Tree $checkDir
Remove-Tree $canary
New-Item -ItemType Directory -Force -Path $checkDir, $canary | Out-Null
# A run's output directory: owned by SYSTEM, console-runner may change what is in it, and
# job.log is a run file SYSTEM made and reads through its own handle.
$runFile = Open-RunFile "$checkDir\job.log"
Invoke-Native "$system\icacls.exe" @($checkDir, '/grant', 'console-runner:(OI)(CI)M') | Out-Null
# A directory of SYSTEM's that a run points a junction at; deleting the run's tree must not
# touch it.
Set-Content -Path "$canary\keep.txt" -Value 'canary'
# Owned by SYSTEM, not Administrators: a cleanup that followed the junction and took ownership
# would show in the owner.
foreach ($item in $canary, "$canary\keep.txt") { Invoke-Native "$system\icacls.exe" @($item, '/setowner', '*S-1-5-18') | Out-Null }
$canaryBefore = (Get-Acl -LiteralPath $canary).Sddl + ' | ' + (Get-Acl -LiteralPath "$canary\keep.txt").Sddl
$checkScript = @'
$ErrorActionPreference = 'Continue'
$system = "$env:SystemRoot\System32"
$dir = 'C:\r\check'
$report = "$dir\check.txt"
function Note([string]$Text) { Add-Content -LiteralPath $report -Value $Text -Encoding UTF8 }
& "$system\whoami.exe" /user /groups | Out-File -LiteralPath $report -Encoding utf8
Note "profile: $env:USERPROFILE"
# Input methods and keyboard layouts (Spike I). English (US) stays first: the display language.
$languages = New-WinUserLanguageList -Language 'en-US'
foreach ($pair in @(@('de-DE', '0407:00000407'), @('pl-PL', '0415:00000415'), @('sv-SE', '041D:0000041D'), @('ja-JP', '0411:{03B5835F-F03C-411B-9CE2-AA23E1171E36}{A76C93D9-5523-4E90-AAFA-4DB112F9AC76}'), @('zh-Hans-CN', '0804:{81D4E9C9-1D3B-41BC-9E6C-4B40BF79E35E}{FA550B04-5AD7-411F-A5AC-CA038EC515D7}'), @('ko-KR', '0412:{A028AE76-01B1-46C2-99C4-ACD9858AE02F}{B5FE1F02-D5F2-4445-9C03-C568F23C99A1}'))) {
  $languages.Add($pair[0])
  $entry = $languages[$languages.Count - 1]
  $entry.InputMethodTips.Clear()
  $entry.InputMethodTips.Add($pair[1])
}
Set-WinUserLanguageList -LanguageList $languages -Force
# The cmdlet returns the list as one object; foreach over the variable enumerates it.
$current = Get-WinUserLanguageList
foreach ($language in $current) { Note ('language {0}: {1}' -f $language.LanguageTag, ($language.InputMethodTips -join ' ')) }
# A desktop for GUI tests: no screen saver (it would lock the session), and a window may take
# the foreground without user input.
Set-ItemProperty -Path 'HKCU:\Control Panel\Desktop' -Name 'ScreenSaveActive' -Value '0'
Set-ItemProperty -Path 'HKCU:\Control Panel\Desktop' -Name 'ForegroundLockTimeout' -Value 0 -Type DWord
# Consoles open in the classic console host, which keeps a hidden console window hidden (a
# terminal the console is handed to would show it).
$conhost = '{B23D10C0-E52E-411E-9D5B-C09FDF709C7D}'
New-Item -Path 'HKCU:\Console\%%Startup' -Force | Out-Null
Set-ItemProperty -Path 'HKCU:\Console\%%Startup' -Name 'DelegationConsole' -Value $conhost
Set-ItemProperty -Path 'HKCU:\Console\%%Startup' -Name 'DelegationTerminal' -Value $conhost
$desktop = Get-ItemProperty -Path 'HKCU:\Control Panel\Desktop'
$console = Get-ItemProperty -Path 'HKCU:\Console\%%Startup'
Note ('desktop: ScreenSaveActive {0}, ForegroundLockTimeout {1}, console host {2}' -f $desktop.ScreenSaveActive, $desktop.ForegroundLockTimeout, ($console.DelegationConsole -eq $conhost -and $console.DelegationTerminal -eq $conhost))
# What a run may do to a file SYSTEM reads: write to it, nothing else.
$runFile = "$dir\job.log"
try { [System.IO.File]::AppendAllText($runFile, "appended by console-runner`n"); Note 'run file: append allowed' } catch { Note "run file: append refused: $_" }
try { Remove-Item -LiteralPath $runFile -Force -ErrorAction Stop; Note 'run file: delete ALLOWED' } catch { Note 'run file: delete refused' }
try { Rename-Item -LiteralPath $runFile -NewName 'moved.log' -ErrorAction Stop; Note 'run file: rename ALLOWED' } catch { Note 'run file: rename refused' }
& "$system\icacls.exe" $runFile /grant 'console-runner:(F)' 2>&1 | Out-Null
if ($LASTEXITCODE -eq 0) { Note 'run file: permission change ALLOWED' } else { Note 'run file: permission change refused' }
& "$system\icacls.exe" $dir /grant 'console-runner:(OI)(CI)(F)' 2>&1 | Out-Null
if ($LASTEXITCODE -eq 0) { Note 'run directory: permission change ALLOWED' } else { Note 'run directory: permission change refused' }
# A tree that locks SYSTEM out, with a junction to a directory of SYSTEM's.
$tree = "$dir\locked"
New-Item -ItemType Directory -Force -Path "$tree\sub" | Out-Null
Set-Content -LiteralPath "$tree\sub\locked.txt" -Value 'locked'
& "$system\cmd.exe" /d /c mklink /j "$tree\sub\link" 'C:\console\canary' 2>&1 | Out-Null
& "$system\icacls.exe" "$tree\sub\locked.txt" /inheritance:r /grant:r 'console-runner:(F)' 2>&1 | Out-Null
& "$system\icacls.exe" "$tree\sub" /inheritance:r /grant:r 'console-runner:(OI)(CI)(F)' 2>&1 | Out-Null
& "$system\icacls.exe" $tree /inheritance:r /grant:r 'console-runner:(OI)(CI)(F)' 2>&1 | Out-Null
Note ('locked tree: junction {0}' -f (Test-Path -LiteralPath "$tree\sub\link\keep.txt"))
Note 'check: done'
'@
Set-Content -Path 'C:\console\tasks\check.ps1' -Value $checkScript -Encoding UTF8
$action = New-ScheduledTaskAction -Execute "$system\WindowsPowerShell\v1.0\powershell.exe" -Argument '-NonInteractive -File C:\console\tasks\check.ps1'
$password = New-Password
Set-LocalUser -Name 'console-runner' -Password (ConvertTo-SecureString -String $password -AsPlainText -Force)
Register-ScheduledTask -TaskName 'console-run-check' -Action $action -User 'console-runner' -Password $password -RunLevel Limited -Force | Out-Null
Remove-Variable -Name password
Start-ScheduledTask -TaskName 'console-run-check'
$deadline = (Get-Date).AddMinutes(5)
while (-not ((Test-Path -LiteralPath "$checkDir\check.txt") -and (Select-String -LiteralPath "$checkDir\check.txt" -Pattern 'check: done' -SimpleMatch -Quiet)) -or (Get-ScheduledTask -TaskName 'console-run-check').State -eq 'Running') {
  if ((Get-Date) -gt $deadline) {
    throw ('the console-runner check did not finish; task result 0x{0:X8}' -f (Get-ScheduledTaskInfo -TaskName 'console-run-check').LastTaskResult)
  }
  Start-Sleep -Seconds 2
}
Unregister-ScheduledTask -TaskName 'console-run-check' -Confirm:$false
$report = @(Get-Content -Path "$checkDir\check.txt")
$report
function Test-Report([string]$Line, [string]$Failure) {
  if (-not ($report -contains $Line)) { throw $Failure }
  Write-Output "ok: $Line"
}
if (-not ($report -match 'Medium Mandatory Level')) { throw 'console-runner does not run at Medium integrity' }
if ($report -match 'BUILTIN\\Administrators') { throw 'console-runner has administrator rights' }
# Matched by input method: Windows stores some tags shortened (pl-PL as pl, ja-JP as ja).
$methods = (@($report -match '^language ') -join ' ').ToUpperInvariant()
foreach ($pair in $inputMethods) {
  if (-not $methods.Contains($pair[1].ToUpperInvariant())) { throw "console-runner does not have the input method $($pair[1]) ($($pair[0]))" }
}
Write-Output 'ok: the input methods and keyboard layouts are in console-runner''s language list'
Test-Report 'desktop: ScreenSaveActive 0, ForegroundLockTimeout 0, console host True' 'the desktop settings of console-runner did not take'
Test-Report 'run file: append allowed' 'console-runner cannot write a run file'
Test-Report 'run file: delete refused' 'console-runner can delete a run file'
Test-Report 'run file: rename refused' 'console-runner can rename a run file'
Test-Report 'run file: permission change refused' 'console-runner can change the permissions of a run file'
Test-Report 'run directory: permission change refused' 'console-runner can change the permissions of the output directory'
$text = [System.Text.Encoding]::UTF8.GetString((Read-RunFile $runFile 0))
$runFile.Dispose()
if (-not $text.Contains('appended by console-runner')) { throw 'SYSTEM does not read what console-runner wrote to its run file' }
Write-Output 'ok: SYSTEM reads the run file through its handle'
Test-Report 'locked tree: junction True' 'the locked tree with its junction was not made'
# Control: the run did lock SYSTEM out of its tree (SYSTEM cannot list it).
$listed = $true
try { $null = Get-ChildItem -LiteralPath "$checkDir\locked" -Force -ErrorAction Stop } catch { $listed = $false }
if ($listed) { throw 'the locked tree did not lock SYSTEM out; the cleanup check proves nothing' }
Write-Output 'control: SYSTEM cannot list the locked tree'
Remove-Tree "$checkDir\locked"
if (Test-Path -LiteralPath "$checkDir\locked") {
  'diag: what is left'
  & "$system\cmd.exe" /d /c dir /s /a /b "$checkDir\locked" 2>&1 | ForEach-Object { "  dir> $_" }
  foreach ($p in "$checkDir\locked", "$checkDir\locked\sub", "$checkDir\locked\sub\locked.txt", "$checkDir\locked\sub\link") {
    & "$system\icacls.exe" $p 2>&1 | ForEach-Object { "  icacls> $_" }
    $item = Get-Item -LiteralPath $p -Force -ErrorAction SilentlyContinue
    if ($item) { "  attributes $p : $($item.Attributes)" }
  }
}if (Test-Path -LiteralPath "$checkDir\locked") { throw 'SYSTEM could not delete a tree that locks it out' }
$canaryAfter = (Get-Acl -LiteralPath $canary).Sddl + ' | ' + (Get-Acl -LiteralPath "$canary\keep.txt").Sddl
if (-not (Test-Path -LiteralPath "$canary\keep.txt") -or $canaryAfter -ne $canaryBefore) { throw "the cleanup followed the junction: $canaryBefore became $canaryAfter" }
Write-Output 'ok: SYSTEM deleted the locked tree and did not follow its junction'
Remove-Tree $checkDir
Remove-Tree $canary
Remove-Item -Force -Path 'C:\console\tasks\check.ps1'
Write-Output '== nothing SYSTEM runs, reads, or finds by name, and no pinned library, is owned or writable by console-runner'
# The SIDs in console-runner's tokens (batch logon and desktop session): the user and its groups.
$tokenSids = @($sid, 'S-1-1-0', 'S-1-5-32-545', 'S-1-5-3', 'S-1-5-4', 'S-1-5-11', 'S-1-5-15', 'S-1-5-113', 'S-1-5-64-10', 'S-1-2-0', 'S-1-2-1')
# Create files, create folders, delete children, delete, change permissions, take ownership,
# generic write, generic all.
$writeMask = 0x2 -bor 0x4 -bor 0x40 -bor 0x10000 -bor 0x40000 -bor 0x80000 -bor 0x40000000 -bor 0x10000000
function Test-Writable([string]$Path) {
  # A missing directory is as dangerous as a writable one if the user could create it.
  $probe = $Path
  while (-not (Test-Path -LiteralPath $probe)) { $probe = Split-Path -Parent $probe; if (-not $probe) { return $true } }
  $acl = Get-Acl -LiteralPath $probe
  # The owner can always change the permissions, whatever the access list says.
  if ($tokenSids -contains $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value) { return $true }
  foreach ($rule in $acl.Access) {
    if ($rule.AccessControlType -ne 'Allow') { continue }
    if ($rule.PropagationFlags -band [Security.AccessControl.PropagationFlags]::InheritOnly) { continue }
    try { $ruleSid = $rule.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value } catch { continue }
    if (($tokenSids -contains $ruleSid) -and (([int64]$rule.FileSystemRights) -band $writeMask)) { return $true }
  }
  return $false
}
# Positive controls: C:\rust is meant to be writable by console-runner, and a directory it owns
# (with no more than read access) is unsafe too; the check must say so for both.
if (-not (Test-Writable $cargoBin)) { throw "the writability check does not detect console-runner's access to $cargoBin" }
Write-Output "control: $cargoBin is writable by console-runner (as intended) and detected"
$owned = 'C:\r\owned'
New-Item -ItemType Directory -Force -Path $owned | Out-Null
Invoke-Native "$system\icacls.exe" @($owned, '/setowner', 'console-runner') | Out-Null
$detected = Test-Writable $owned
Remove-Tree $owned
if (-not $detected) { throw "the writability check does not detect a directory owned by console-runner" }
Write-Output 'control: a directory owned by console-runner (read access only) is detected'
$unsafe = @()
$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine') -split ';' | Where-Object { $_.Trim() }
foreach ($entry in @($machinePath) + @('C:\console', 'C:\console\tasks', 'C:\console\active', 'C:\r', $devCache)) {
  $dir = [Environment]::ExpandEnvironmentVariables($entry.Trim()).TrimEnd('\')
  if (Test-Writable $dir) { $unsafe += $dir; Write-Output "unsafe: $dir" } else { Write-Output "ok: $dir" }
}
if (($machinePath | ForEach-Object { $_.Trim().TrimEnd('\') }) -contains $cargoBin) { $unsafe += "$cargoBin on the machine Path" }
if ($unsafe.Count -gt 0) { throw ('owned or writable by console-runner or its groups: ' + ($unsafe -join ', ')) }
Write-Output '== probe3 done'
exit 0
