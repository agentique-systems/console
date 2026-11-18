# Temporary probe (removed before the work package ends): what the Windows builder image offers
# for desktop sessions, input methods, and SYSTEM's cleanup tools. Run as SYSTEM through
# `remote run --as-system` with this file as cargo's runner.
$ErrorActionPreference = 'Continue'
$ProgressPreference = 'SilentlyContinue'
$system = "$env:SystemRoot\System32"
function Section([string]$Title) { Write-Output ''; Write-Output "==== $Title" }
Section 'os'
Get-CimInstance Win32_OperatingSystem | Select-Object Caption, Version, BuildNumber, OSLanguage | Format-List | Out-String -Width 200
Get-CimInstance Win32_VideoController | Select-Object Name, CurrentHorizontalResolution, CurrentVerticalResolution, CurrentRefreshRate | Format-List | Out-String -Width 200
& "$system\whoami.exe" /user /priv
Section 'defender'
Get-MpComputerStatus | Select-Object AMRunningMode, RealTimeProtectionEnabled, AntivirusEnabled, AMProductVersion | Format-List | Out-String -Width 200
Section 'language capabilities (ja, zh, ko, de, pl, sv)'
Get-WindowsCapability -Online | Where-Object { $_.Name -match 'ja-JP|zh-CN|ko-KR|JPAN|HANS|KORE|de-DE|pl-PL|sv-SE' } | Select-Object Name, State | Format-Table -AutoSize | Out-String -Width 200
Section 'TIP registrations'
foreach ($clsid in '{03B5835F-F03C-411B-9CE2-AA23E1171E36}', '{81D4E9C9-1D3B-41BC-9E6C-4B40BF79E35E}', '{A028AE76-01B1-46C2-99C4-ACD9858AE02F}') {
  "$clsid registered: $(Test-Path "HKLM:\SOFTWARE\Microsoft\CTF\TIP\$clsid")"
}
Get-ChildItem "$system\IME" -ErrorAction SilentlyContinue | Select-Object Name | Format-Table | Out-String
Section 'CJK fonts'
Get-ChildItem "$env:SystemRoot\Fonts" -ErrorAction SilentlyContinue | Where-Object { $_.Name -match '^(YuGoth|msyh|malgun|meiryo|msgothic|simsun)' } | Select-Object Name | Format-Table | Out-String
Section 'language cmdlets'
Get-Command Install-Language, Get-InstalledLanguage, Set-WinUserLanguageList, Get-WinUserLanguageList -ErrorAction SilentlyContinue | Select-Object Name, Source | Format-Table | Out-String
Section 'install Language.Basic ja-JP and Language.Fonts.Jpan (timing)'
foreach ($name in 'Language.Basic~~~ja-JP~0.0.1.0', 'Language.Fonts.Jpan~~~und-JPAN~0.0.1.0') {
  $started = Get-Date
  try { Add-WindowsCapability -Online -Name $name -ErrorAction Stop | Select-Object Online, RestartNeeded | Format-List | Out-String } catch { "error: $_" }
  "$name took $([int]((Get-Date) - $started).TotalSeconds) s; state now $((Get-WindowsCapability -Online -Name $name).State)"
}
foreach ($clsid in '{03B5835F-F03C-411B-9CE2-AA23E1171E36}') { "$clsid registered after install: $(Test-Path "HKLM:\SOFTWARE\Microsoft\CTF\TIP\$clsid")" }
Section 'junction semantics of takeown /r and icacls /t on a tree that locks SYSTEM out'
$root = 'C:\probe'
function Show-Owner([string]$Path) { $acl = Get-Acl -LiteralPath $Path -ErrorAction SilentlyContinue; if ($acl) { "$Path owner $($acl.Owner); " + (($acl.Access | ForEach-Object { "$($_.IdentityReference)=$($_.FileSystemRights)" }) -join ', ') } else { "$Path unreadable" } }
function New-LockedTree([string]$Tree, [string]$Canary) {
  New-Item -ItemType Directory -Force -Path $Canary, "$Tree\sub" | Out-Null
  Set-Content -Path "$Canary\keep.txt" -Value 'canary'
  & "$system\icacls.exe" $Canary /setowner '*S-1-5-18' /t /c /q | Out-Null
  & "$system\cmd.exe" /d /c mklink /j "$Tree\sub\link" $Canary | Out-Null
  Set-Content -Path "$Tree\sub\locked.txt" -Value 'locked'
  # What a hostile run could do to its own files: owner console-runner, nobody else allowed in.
  & "$system\icacls.exe" "$Tree\sub\locked.txt" /setowner 'console-runner' /c /q
  & "$system\icacls.exe" "$Tree\sub\locked.txt" /inheritance:r /grant:r 'console-runner:(F)' /c /q
  & "$system\icacls.exe" "$Tree\sub" /setowner 'console-runner' /c /q
  & "$system\icacls.exe" "$Tree\sub" /inheritance:r /grant:r 'console-runner:(OI)(CI)(F)' /c /q
  & "$system\icacls.exe" $Tree /setowner 'console-runner' /c /q
}
foreach ($variant in 'skipsl', 'plain') {
  $tree = "$root\tree-$variant"; $canary = "$root\canary-$variant"
  New-LockedTree $tree $canary
  "-- variant $variant"
  'before:'; Show-Owner $canary; Show-Owner "$canary\keep.txt"
  "rmdir alone: exit $(& "$system\cmd.exe" /d /c rmdir /s /q $tree 2>&1; $LASTEXITCODE); tree still there: $(Test-Path $tree)"
  if ($variant -eq 'skipsl') { & "$system\takeown.exe" /f $tree /a /r /d y /skipsl } else { & "$system\takeown.exe" /f $tree /a /r /d y }
  "takeown exit $LASTEXITCODE"
  'after takeown:'; Show-Owner $canary; Show-Owner "$canary\keep.txt"; Show-Owner "$tree\sub"; Show-Owner "$tree\sub\locked.txt"
  & "$system\icacls.exe" $tree /grant '*S-1-5-18:(OI)(CI)(F)' /t /c /l /q
  "icacls /grant /t /l exit $LASTEXITCODE"
  'after icacls:'; Show-Owner $canary; Show-Owner "$canary\keep.txt"
  & "$system\cmd.exe" /d /c rmdir /s /q $tree
  "tree gone: $(-not (Test-Path $tree)); canary file kept: $(Test-Path "$canary\keep.txt")"
}
Section 'LSA secret through Add-Type (store and delete a probe secret)'
try {
  Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class ConsoleLsaProbe {
  [StructLayout(LayoutKind.Sequential)] struct UnicodeString { public ushort Length; public ushort MaximumLength; public IntPtr Buffer; }
  [StructLayout(LayoutKind.Sequential)] struct ObjectAttributes { public int Length; public IntPtr RootDirectory; public IntPtr ObjectName; public uint Attributes; public IntPtr SecurityDescriptor; public IntPtr SecurityQualityOfService; }
  [DllImport("advapi32.dll")] static extern uint LsaOpenPolicy(IntPtr system, ref ObjectAttributes attributes, uint access, out IntPtr policy);
  [DllImport("advapi32.dll")] static extern uint LsaStorePrivateData(IntPtr policy, ref UnicodeString key, IntPtr data);
  [DllImport("advapi32.dll")] static extern uint LsaStorePrivateData(IntPtr policy, ref UnicodeString key, ref UnicodeString data);
  [DllImport("advapi32.dll")] static extern uint LsaClose(IntPtr policy);
  [DllImport("advapi32.dll")] static extern uint LsaNtStatusToWinError(uint status);
  static UnicodeString Make(string text) {
    var s = new UnicodeString();
    s.Buffer = Marshal.StringToHGlobalUni(text);
    s.Length = (ushort)(text.Length * 2);
    s.MaximumLength = (ushort)(text.Length * 2 + 2);
    return s;
  }
  public static void Store(string key, string value) {
    var attributes = new ObjectAttributes();
    IntPtr policy;
    uint status = LsaOpenPolicy(IntPtr.Zero, ref attributes, 0x20, out policy);
    if (status != 0) throw new System.ComponentModel.Win32Exception((int)LsaNtStatusToWinError(status));
    var name = Make(key);
    try {
      if (value == null) { status = LsaStorePrivateData(policy, ref name, IntPtr.Zero); }
      else { var data = Make(value); try { status = LsaStorePrivateData(policy, ref name, ref data); } finally { Marshal.FreeHGlobal(data.Buffer); } }
      if (status != 0) throw new System.ComponentModel.Win32Exception((int)LsaNtStatusToWinError(status));
    } finally { Marshal.FreeHGlobal(name.Buffer); LsaClose(policy); }
  }
}
'@
  [ConsoleLsaProbe]::Store('ConsoleProbe', 'probe-value')
  'stored'
  [ConsoleLsaProbe]::Store('ConsoleProbe', $null)
  'deleted'
} catch { "error: $_" }
Section 'winlogon key and its ACL'
Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon' | Select-Object AutoAdminLogon, DefaultUserName, DefaultDomainName, ForceAutoLogon, Shell | Format-List | Out-String
(Get-Acl 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon').Access | Select-Object IdentityReference, RegistryRights | Format-Table | Out-String -Width 200
Section 'policies that block auto-logon or lock the desktop'
Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System' -ErrorAction SilentlyContinue | Select-Object legalnoticecaption, legalnoticetext, DisableCAD, InactivityTimeoutSecs, EnableFirstLogonAnimation | Format-List | Out-String
Section 'sessions and console-runner'
& "$system\query.exe" user 2>&1
Get-LocalUser -Name console-runner -ErrorAction SilentlyContinue | Select-Object Name, Enabled, PasswordLastSet | Format-List | Out-String
Test-Path 'C:\Users\console-runner'
Section 'EC2Launch v2 config'
Get-Content "$env:ProgramData\Amazon\EC2Launch\config\agent-config.yml" -ErrorAction SilentlyContinue
Section 'power: display timeout'
& "$system\powercfg.exe" /query SCHEME_CURRENT SUB_VIDEO VIDEOIDLE
Section 'threats detected'
Get-MpThreatDetection | Select-Object ThreatID, ProcessName, Resources | Format-List | Out-String -Width 300
& "$system\cmd.exe" /d /c rmdir /s /q $root
Section 'done'
exit 0
