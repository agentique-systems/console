# README, "Clone, bootstrap, build, test": cargo xtask vt.
Set-Location console
cargo xtask vt
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
