# README, Prerequisites, Windows: Git (git-scm.com). Run as administrator; the installer puts
# Git on the machine's Path. The installer is pinned by version and SHA-256.
$dl = 'C:\console\dl'
New-Item -ItemType Directory -Force -Path $dl | Out-Null
Write-Output 'Git for Windows @GIT_VERSION@'
Invoke-WebRequest -UseBasicParsing -Uri '@GIT_URL@' -OutFile "$dl\git.exe"
$actual = (Get-FileHash -Algorithm SHA256 -Path "$dl\git.exe").Hash.ToLowerInvariant()
if ($actual -ne '@GIT_SHA@') { throw "sha256 mismatch for Git: $actual" }
$process = Start-Process -FilePath "$dl\git.exe" -ArgumentList '/VERYSILENT', '/NORESTART', '/NOCANCEL', '/SP-', '/SUPPRESSMSGBOXES' -Wait -PassThru
if (@(0, 3010) -notcontains $process.ExitCode) { exit $process.ExitCode }
