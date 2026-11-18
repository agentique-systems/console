# README, "Clone, bootstrap, build, test": cargo xtask ci.
Set-Location console
cargo xtask ci
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
