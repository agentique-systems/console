# Temporary probe (removed before the work package ends): which SYSTEM cleanup deletes a tree a
# run locked (runner-owned, runner-only ACLs, a runner-owned junction to a SYSTEM directory)
# without touching the junction's target. Run as SYSTEM.
$ErrorActionPreference = 'Continue'
$system = "$env:SystemRoot\System32"
$root = 'C:\probe6'
& "$system\cmd.exe" /d /c rmdir /s /q $root 2>&1 | Out-Null
New-Item -ItemType Directory -Force -Path "$root\empty" | Out-Null
function Sddl([string]$Path) { (Get-Acl -LiteralPath $Path).Sddl }
function New-Case([string]$Name) {
  $tree = "$root\$Name\tree"; $canary = "$root\$Name\canary"
  New-Item -ItemType Directory -Force -Path "$tree\sub", $canary | Out-Null
  Set-Content -LiteralPath "$canary\keep.txt" -Value 'canary'
  foreach ($p in $canary, "$canary\keep.txt") { & "$system\icacls.exe" $p /setowner '*S-1-5-18' /q | Out-Null }
  Set-Content -LiteralPath "$tree\sub\locked.txt" -Value 'locked'
  & "$system\cmd.exe" /d /c mklink /j "$tree\sub\link" $canary | Out-Null
  # What a run does to its own files: owner console-runner, nobody else allowed in.
  & "$system\icacls.exe" "$tree\sub\link" /setowner 'console-runner' /l /q | Out-Null
  & "$system\icacls.exe" "$tree\sub\link" /inheritance:r /grant:r 'console-runner:(F)' /l /q | Out-Null
  & "$system\icacls.exe" "$tree\sub\locked.txt" /setowner 'console-runner' /q | Out-Null
  & "$system\icacls.exe" "$tree\sub\locked.txt" /inheritance:r /grant:r 'console-runner:(F)' /q | Out-Null
  foreach ($p in "$tree\sub", $tree) {
    & "$system\icacls.exe" $p /setowner 'console-runner' /q | Out-Null
    & "$system\icacls.exe" $p /inheritance:r /grant:r 'console-runner:(OI)(CI)(F)' /q | Out-Null
  }
  [pscustomobject]@{ Tree = $tree; Canary = $canary; Before = (Sddl $canary) + ' | ' + (Sddl "$canary\keep.txt") }
}
function Report([string]$Name, $Case) {
  $after = (Sddl $Case.Canary) + ' | ' + (Sddl "$($Case.Canary)\keep.txt")
  "${Name}: tree deleted $(-not (Test-Path -LiteralPath $Case.Tree)); canary kept $(Test-Path -LiteralPath "$($Case.Canary)\keep.txt"); canary unchanged $($after -eq $Case.Before)"
  if ($after -ne $Case.Before) { "  before $($Case.Before)"; "  after  $after" }
  $listed = $true; try { $null = Get-ChildItem -LiteralPath $Case.Tree -Force -ErrorAction Stop } catch { $listed = $false }
  if (Test-Path -LiteralPath $Case.Tree) { "  tree still listable by SYSTEM: $listed" }
}
"== link ACL as made"
$c0 = New-Case 'control'
& "$system\icacls.exe" "$($c0.Tree)" 2>&1 | ForEach-Object { "  > $_" }
$listed = $true; try { $null = Get-ChildItem -LiteralPath $c0.Tree -Force -ErrorAction Stop } catch { $listed = $false }
"control: SYSTEM can list the locked tree: $listed"

"== S1: takeown /r /skipsl, icacls /t /l (top only? no: whole tree), rmdir"
$c1 = New-Case 's1'
& "$system\takeown.exe" /f $c1.Tree /a /r /d y /skipsl 2>&1 | ForEach-Object { "  > $_" }
& "$system\cmd.exe" /d /c rmdir /s /q $c1.Tree 2>&1 | ForEach-Object { "  rmdir> $_" }
Report 'S1 (takeown /r /skipsl, rmdir)' $c1

"== S2: walk real directories (takeown, icacls) and takeown each junction object non-recursively, rmdir"
$c2 = New-Case 's2'
foreach ($dir in $c2.Tree, "$($c2.Tree)\sub") {
  & "$system\takeown.exe" /f $dir /a 2>&1 | ForEach-Object { "  > $_" }
  & "$system\icacls.exe" $dir /grant '*S-1-5-18:F' /q 2>&1 | ForEach-Object { "  > $_" }
}
& "$system\takeown.exe" /f "$($c2.Tree)\sub\link" /a 2>&1 | ForEach-Object { "  link> $_" }
& "$system\icacls.exe" "$($c2.Tree)\sub\link" /grant '*S-1-5-18:F' /l /q 2>&1 | ForEach-Object { "  link> $_" }
& "$system\cmd.exe" /d /c rmdir /s /q $c2.Tree 2>&1 | ForEach-Object { "  rmdir> $_" }
Report 'S2 (walk, takeown on the link, icacls /l, rmdir)' $c2

"== S3: robocopy /MIR /B /XJ from an empty directory, then rmdir"
$c3 = New-Case 's3'
& "$system\Robocopy.exe" "$root\empty" $c3.Tree /MIR /B /XJ /R:0 /W:0 /NFL /NDL /NJH /NJS /NP 2>&1 | ForEach-Object { "  robocopy> $_" }
"  robocopy exit $LASTEXITCODE"
& "$system\cmd.exe" /d /c rmdir /s /q $c3.Tree 2>&1 | ForEach-Object { "  rmdir> $_" }
Report 'S3 (robocopy /MIR /B /XJ, rmdir)' $c3

"== S4: walk real directories (takeown, icacls), robocopy /B /XJ on what is left, rmdir"
$c4 = New-Case 's4'
foreach ($dir in $c4.Tree, "$($c4.Tree)\sub") {
  & "$system\takeown.exe" /f $dir /a 2>&1 | Out-Null
  & "$system\icacls.exe" $dir /grant '*S-1-5-18:F' /q 2>&1 | Out-Null
}
& "$system\cmd.exe" /d /c rmdir /s /q $c4.Tree 2>&1 | ForEach-Object { "  rmdir> $_" }
Report 'S4 (walk, rmdir)' $c4

& "$system\cmd.exe" /d /c rmdir /s /q $root 2>&1 | Out-Null
"== probe6 done"
exit 0
