# README, Prerequisites, Windows: the Visual Studio Build Tools with the "Desktop development
# with C++" workload (the MSVC compiler plus a Windows SDK; the workload's recommended
# components include the SDK). Run as administrator. The bootstrapper is pinned by version and
# SHA-256.
$dl = 'C:\console\dl'
New-Item -ItemType Directory -Force -Path $dl | Out-Null
Write-Output 'Visual Studio Build Tools @VS_VERSION@'
Invoke-WebRequest -UseBasicParsing -Uri '@VS_URL@' -OutFile "$dl\vs_buildtools.exe"
$actual = (Get-FileHash -Algorithm SHA256 -Path "$dl\vs_buildtools.exe").Hash.ToLowerInvariant()
if ($actual -ne '@VS_SHA@') { throw "sha256 mismatch for the Build Tools: $actual" }
$process = Start-Process -FilePath "$dl\vs_buildtools.exe" -ArgumentList '--quiet', '--wait', '--norestart', '--nocache', '--add', 'Microsoft.VisualStudio.Workload.VCTools', '--includeRecommended' -Wait -PassThru
if (@(0, 3010) -notcontains $process.ExitCode) { exit $process.ExitCode }
