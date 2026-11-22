# Linux P0 checklist (draft, M3-03)

Spec §13.1 rule 2: at M3 exit every P0 requirement that passes on Windows must pass on Linux,
with the same gates. This draft lists each P0 row of spec §16 with its Linux evidence so far and
what is still missing; M3-18 turns it into the exit's table. "Window" evidence is the Linux
desktop driver (`apps/console/tests/linux`, AT-SPI and XTEST on the farm's Xvfb desktop, as the
builder's standard user `runner`, bash as the login shell); "headless" is
`integration-tests/tests/scenarios_m1.rs` and the other integration tests on a Linux arm64
builder. Run IDs are `xtask remote run` IDs.

RUNS_PLACEHOLDER

| ID | Requirement | Linux evidence | Missing |
|---|---|---|---|
ROWS_PLACEHOLDER
