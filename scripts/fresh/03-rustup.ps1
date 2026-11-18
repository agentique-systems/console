# README, Prerequisites, Windows: rustup (rustup.rs), as the user. rustup-init is pinned by
# version and SHA-256. The pinned toolchain of rust-toolchain.toml installs itself on the first
# cargo command in the repository.
$dl = Join-Path $env:TEMP 'rustup'
New-Item -ItemType Directory -Force -Path $dl | Out-Null
Write-Output 'rustup-init @RUSTUP_VERSION@'
Invoke-WebRequest -UseBasicParsing -Uri '@RUSTUP_URL@' -OutFile "$dl\rustup-init.exe"
$actual = (Get-FileHash -Algorithm SHA256 -Path "$dl\rustup-init.exe").Hash.ToLowerInvariant()
if ($actual -ne '@RUSTUP_SHA@') { throw "sha256 mismatch for rustup-init: $actual" }
& "$dl\rustup-init.exe" -y
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
