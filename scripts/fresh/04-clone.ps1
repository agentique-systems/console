# README, "Clone, bootstrap, build, test": git clone. The run's git bundle of HEAD stands in
# for the GitHub repository (the machine has no credentials for it).
git clone $env:CONSOLE_BUNDLE console
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
