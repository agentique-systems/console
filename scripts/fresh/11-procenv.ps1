# The M0-19 follow-up: the procenv tests of console-platform, in the interactive session.
Set-Location console
cargo nextest run -p console-platform --test procenv_windows
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
