#!/usr/bin/env bash
# Integration gate. Usage: scripts/ci-gate.sh [-p crate ...]   (default: workspace default-members)
# Runs fmt, clippy -D warnings, nextest, cargo deny. Exits non-zero on the first failure.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
SCOPE=("$@")
step() { echo; echo "=== $* ==="; }

step "fmt";    cargo fmt --all --check
step "clippy"; scripts/cargo-slot clippy ${SCOPE[@]+"${SCOPE[@]}"} --all-targets -- -D warnings
step "tests";  scripts/cargo-slot nextest run ${SCOPE[@]+"${SCOPE[@]}"} --profile ci --no-tests=warn
if command -v cargo-deny >/dev/null && [[ -f deny.toml ]]; then
  step "deny"; cargo deny check licenses advisories bans
else
  echo "WARN: cargo-deny or deny.toml missing - license gate skipped"
fi
echo; echo "GATE PASSED"
