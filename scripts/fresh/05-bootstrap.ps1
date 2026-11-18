# README, "Clone, bootstrap, build, test": cargo xtask bootstrap.
Set-Location console
cargo xtask bootstrap
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
