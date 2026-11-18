# README, "Clone, bootstrap, build, test": cargo xtask conpty.
Set-Location console
cargo xtask conpty
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
