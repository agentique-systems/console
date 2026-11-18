# README, "Clone, bootstrap, build, test": cargo build, then the GUI crates.
Set-Location console
cargo build
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo build -p console
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
