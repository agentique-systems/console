# Linux P0 checklist (draft, M3-03)

Spec §13.1 rule 2: at M3 exit every P0 requirement that passes on Windows must pass on Linux,
with the same gates. This draft lists each P0 row of spec §16 with its Linux evidence so far and
what is still missing; M3-18 turns it into the exit's table.

* **Window**: the Linux desktop driver (`apps/console/tests/linux`, AT-SPI and XTEST) on the
  farm's Xvfb desktop (Ubuntu 24.04 arm64, lavapipe, `runner` with bash as login shell), the
  same scenario list and checks as the Windows drivers. Named checks and screenshots are in each
  run's results (`criterion/<scenario>/results.json`, `screenshots/*.png`).
* **Headless**: `integration-tests/tests/scenarios_m1.rs` (A, C, D, E, F, G with bash on
  Linux) and the other integration and contract suites on a Linux arm64 builder.

Runs (`xtask remote run` IDs): RUNS_LIST

| ID | Requirement | Linux evidence | Missing for parity |
|---|---|---|---|
ROWS
