# M3: remote-run slots (binding for every M3 work package)

The human's PC allows at most **three** local (two while the human is gaming) `xtask remote run` watchers at a time across all agents
and the lead. Before **every** remote run (including `xtask bench` and `remote try`):

1. Run `pwsh -File C:\Users\phili\AppData\Local\Temp\claude\ba6e7f80ee4264a4\b37651bf-9aeb-40bb-a419-573e63f99848\scratchpad\slot.ps1`.
   - Exit 0: a slot is free; start your run at once.
   - Exit 3: still busy after 9 minutes; run it again (do something else meanwhile if you can).
2. At most one remote run of yours at a time. No local builds, no `cargo`, no `cargo-slot`.
3. If the harness stops your local watcher (low memory), the remote run continues: never relaunch
   it; read its result with
   `pwsh -File C:\Users\phili\AppData\Local\Temp\claude\ba6e7f80ee4264a4\b37651bf-9aeb-40bb-a419-573e63f99848\scratchpad\cwlog.ps1 -Instance <builder id>`.
   If the builder was lost (spot interruption) after your watcher stopped, say so in your report
   and wait for the lead; do not start the run again yourself.
4. Never `remote sweep`. Never take focus or capture the screen on the human's PC.
