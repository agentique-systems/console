# Benchmarks: harness, reference builders, spreads

Spec §1.5 (metrics, 10 % rule), §15.1 "Performance gates". Code: `benchmarks/`,
`cargo xtask bench` (`xtask/src/bench.rs`), bench targets `benchmarks/benches/suite.rs`,
`apps/console-host/benches/m04.rs`, `crates/console-kernel/benches/m05.rs`,
`crates/console-terminal/benches/vt.rs`. Operator notes: `docs/infra/remote.md`.

## Running

`cargo xtask bench --os windows|linux-arm64 [--metric <id>]... [--save-baseline]` runs every
registered benchmark with one `cargo bench` on a reference builder (`remote run --exclusive
--instance-type`): `c7g.4xlarge` for linux-arm64 and `c7i.2xlarge` for windows, spot or
on demand but always that type, alone on the instance. Each bench target judges its own metrics
against `benchmarks/baselines/<os>/` on the builder (exit status non-zero on a regression over
10 %, a missing baseline, or a metric that did not run) and the result files come back to
`benchmarks/results/<os>/` (git-ignored). `--save-baseline` stores the run as baselines (state
`quiet`, because the builder is exclusive); they are copied into `benchmarks/baselines/<os>/` for
review and commit. `--slow <metric>=<ns>` adds a delay to every timed operation of that metric
(environment variable `CONSOLE_BENCH_SLOWDOWN`), to show that the gate fails for it only.

## Metrics

Optimised (`cargo bench` profile, never `--release`).

| Id | What |
|---|---|
| `M-04.codec.{encode,decode}.{key,screen50,lines64k}` | C-2.0 codec, ns per message |
| `M-04.ipc.ping.{blocking,async}` | local endpoint round trip, ns |
| `M-07.ipc.connect` | connect + Hello, ns |
| `M-04.host.{console_share,input_to_pty_written,pty_read_to_screen}` | Console's share of a keystroke through a session host (Spike H method), ns |
| `M-05.pwsh`, `M-05.bash` (Linux only) | submit to running (Spike K method), ns |
| `vt.throughput.{plain,sgr,tui}` | emulator throughput through the adapter, MiB/s |
| `M-05.e2e.{pwsh,winps,gitbash}` (Windows), `M-05.e2e.{bash,zsh,fish,pwsh}` (Linux) | submit to running end to end: `submit_command` → the delta that starts the run, through a real daemon and session host; trivial command, program time excluded; PowerShell 7, Windows PowerShell 5.1, Git Bash (Prompt level); bash, zsh, fish (Prompt level, measured once its profile runs at that level), PowerShell 7, ns |

The end-to-end M-05 is the test target `benchmarks/tests/m05e2e.rs`, not a `cargo bench` target:
session hosts start detached from the daemon's job (spec §6.3), which `cargo bench`'s job object
forbids on Windows. `cargo xtask bench` therefore runs a second remote command on the reference
builder of the platform, Windows and Linux alike (`remote run --direct-nextest ...
--cargo-profile bench --no-capture -E 'binary(m05e2e)'`), whose driver arguments travel in
`CONSOLE_BENCH_ARGS` (`;`-separated); a shell the machine does not have at the level expected
prints `SKIP`; its
results and baselines join those of the `cargo bench` command. The test installs the pinned
ConPTY pair beside the programs, as an installation does (optimised builds load it only from
there). Each sample waits for the kernel to be idle and then 250 ms more, because a PowerShell
kernel says "ready" 100 ms after a run ended (`SettleMs` in `kernel.ps1`, which absorbs a late
Ctrl-C): a command submitted within 100 ms of the previous run's end waits for the rest. That
is not part of M-05 (idle kernel), but it is a visible cost of back-to-back commands; with the
settle inside the sample, the p50 was 104 ms and the p95 112 ms.

Not registered yet: M-01, M-06, M-09, M-10 (they need the GUI, the daemon, or long runs). M-02
and M-03 are measured on an EC2 desktop, see below, and not gated. M-08 runs on its own; see
"M-08: the output flood" below. M-06 and M-10 are measured by Spike S (M3-17,
`docs/progress/spikes/S.md`: `benchmarks/tests/scale.rs` on the reference builders, the window's
frame timer on the desktops), not gated.

## M-08: the output flood

`cargo xtask bench --os windows --metric M-08 [--save-baseline]` runs
`benchmarks/tests/flood.rs` (feature `flood`) on the reference builder: `remote run --exclusive
--instance-type <reference> --scratch-volume 20 --direct-nextest --prepare "build --profile bench
-p consoled -p console-host" -- nextest run --cargo-profile bench --profile ci -p
console-benchmarks --features console-benchmarks/flood --test flood`. It cannot be a `cargo
bench` target: the daemon starts session hosts detached, which cargo's job forbids on Windows.
It runs alone (`--metric M-08` only, no `--slow`), writes its results like the bench targets,
always offers them as baseline candidates (collected with `--save-baseline`), and judges them
when baselines of M-08 exist. Its temporary directories (the store stages' stores, the daemon's
data directory) are on the builder's scratch volume (`CONSOLE_SCRATCH_DIR`, since M2-16): a new
builder's root volume is restored lazily from its image, and 5 of 8 M2-14 runs met chunk-file
flushes of 150–900 ms that way.

| Id | What |
|---|---|
| `M-08.flood.ingest` | 1 GB of 80-byte lines (79 ASCII characters and a newline) from a Raw kernel through the real daemon, session host, and pseudoterminal: kernel bytes per second from the run's first growth to its end in the client's document deltas, per quarter of the flood, MB/s; the daemon publishes a size delta when it plans the commit, at most one commit before it is durable, which over 1 GB leaves the rate unchanged |
| `M-08.flood.live_cell` | meanwhile, key event sent by a client into another surface's live cell → the screen update with its echo at the client, ns (p95); no GUI |
| `M-08.idle.live_cell` | the same with nothing else running: the reference of the "× 2" rule |
| `M-08.stage.pty` | the kernel through the pseudoterminal alone (pinned ConPTY on Windows), read and thrown away, MB/s |
| `M-08.stage.host` | the kernel through a `console-host` binary to a stand-in daemon that acknowledges at once (pseudoterminal, scanner, emulator, line conversion, framing), MB/s |
| `M-08.stage.store` | the store's work for the same lines: writer, the lines written to the chunk file with every message (ADR-114; every 256 KB before M3-07), a transaction (chunk files flushed, rows, size delta, budget check, acknowledged sequence) every 256 KB (spec §10.2), a 64 MB surface budget so that output is removed as it goes, called in order on one thread, MB/s; a second line with 1 MiB commits; since M2-14 each stops after 12 s and reports the rate over what it did |

Printed besides (M2-14, M2-16, M3-07; not metrics): the pseudoterminal stage's reads, their
mean size, and the kernel's CPU time (Linux: `/proc/<pid>/stat`), which shows when the terminal
itself is the limit; how long a write's credit takes to come back through the store thread;
whether the live cell's p95 during the flood is within twice its idle p95; the session host's
work without its I/O on the
first 32 MiB the pseudoterminal gave, one thread: the emulator alone, then with the lines in
their wire form, then with their encoding, then with the engine's marker scanning and framing
into messages, and the real engine (`console_session::Engine` with a daemon `Link` in memory)
beside the daemon's decoding of its frames; the host stage's CPU time and, for a `console-host`
built with its feature `profile`, its timing counters (reader, loop with its longest turn,
writer), also those of
the end-to-end flood's session host; the daemon's CPU time during the flood; the store's work through the daemon's store thread with its flush
thread and the daemon's flush policy, the host instant within its credit window; the idle steps
that build the search index after the 256 KB stage, p50/p99/slowest of the indexing steps and
of the checkpoints apart, and the first checkpoint, of what the stage's commits left in the
write-ahead log (the frames and its time); a write through a file's handle while the file is
flushed through a duplicate of that handle, and through the file opened again; and, for the
end-to-end flood, how often and by how much the client
saw the run grow, the chunk files kept, and the daemon log's warnings (among them the store
thread's report of commits slower than 100 ms, with their time split into preparing, flushing,
and committing).

The test also fails on the functional parts of Scenario H and §10.3: the flood finishes within
90 s with every line, its last lines are fetched back, its oldest lines were removed while it ran
(surface budget 500 MB), its surface holds at most 500 MB of chunk files afterwards, and the
daemon's working set grows by less than 128 MiB. It prints `TARGET met / NOT met` for ≥ 50 MB/s,
for the live cell's p95 within twice its idle p95, and for the slowest idle step of indexing
within 25 ms (with the slowest checkpoint and the first after the store stage's commits beside
it); those are reported, not gated.

Not measured: the GUI's part of M-02/M-03 under the flood (the M-02/M-03 desktop driver of M1-11
would have to type while this runs), and "search finds a line near the end" (M2-05).

### Numbers (windows, c7i.2xlarge, exclusive)

| Stage | Run 1 (8f2c, before fixes) | Run 2 (f629) | Run 3 (c159, baselines) |
|---|---:|---:|---:|
| pty (pinned ConPTY 1.25) | 34.0 MB/s (Rust console stdout) | 165.3 MB/s (64 KiB writes) | 162.9 MB/s |
| host (pty + session host) | 32.2 MB/s | 48.5 MB/s | 47.1 MB/s |
| store (256 KB commits) | 20.3 MB/s | 22.0 MB/s | 21.8 MB/s |
| store (1 MiB commits) | | | 48.5 MB/s |
| end to end (ingest, p50 of quarters) | 13.2 MB/s (19.6, 11.7, 8.9, 18.1) | 30.1 MB/s (29.7, 30.5, 29.7, 30.3) | 29.0 MB/s (28.2, 29.7, 28.2, 30.0) |
| live cell p95, idle / during the flood | 0.39 ms / 29.3 ms | 0.24 ms / 1.00 ms | 0.35 ms / 0.85 ms |
| daemon working set before / peak | 13 / 20 MiB | 13 / 24 MiB | 13 / 24 MiB |
| after: lines / first kept / chunk bytes kept | 12,500,001 / 7,276,613 / 475 MB | 12,500,001 / 7,343,950 / 469 MB | 12,500,001 / 7,327,530 / 471 MB |

Run 1 findings: (1) input to the echo cell waited behind every job on the store thread, the
flood's flushes included (`Plan::after_queued_work`); (2) one commit per 256 KB costs the store
a new chunk file and three flushes to disk (the chunk before and after its rename, the WAL),
whatever it carries: about 12 ms per 256 KB on this builder; (3) the pinned ConPTY alone
moves 34 MB/s with the kernel writing through Rust's console stdout (UTF-16 pieces of 8 KiB).

Fixes before run 2 (all in `2f135b0`): input waits only behind commands and input of its own
kernel session still queued on the store thread (`consoled` hub, `Core::host_order`); a
session's output that reaches the flush size while its previous acknowledgement is still on its
way waits for it and goes with the next flush (group commit, ADR-113); the flood
kernel writes 64 KiB blocks with one write each, as `cat` does. The pinned ConPTY is not the
limit (165 MB/s); the session host is just below the target and the store is the limit end to
end.

Run 3 breaks the store's commit down (per commit, Windows reference builder): 256 KB — 12.0 ms:
lines 1.05 ms, chunk file 8.1 ms, rows 0.03 ms, commit 2.8 ms; 1 MiB — 20.2 ms: lines 4.1 ms,
chunk file 12.2 ms, rows 0.05 ms, commit 3.9 ms. So a commit costs about 9.3 ms whatever it
carries (a new chunk file flushed before and after its rename, §10.2, and the WAL flush) plus
about 10.9 ms per MiB. The daemon's commits under the flood average about half the 1 MB credit
window (§10.3: the unflushed tail of a session), which bounds the store at about 35 MB/s;
end to end it is 29–30 MB/s. M-08's 50 MB/s needs the fixed cost of a commit to fall well below
10 ms or commits to carry more than the 1 MB window allows (see the M2-06 report: proposals).
The session host alone is at 47–48 MB/s (emulator, line conversion, framing).

Baselines: none stored. Run 3's M-08 baselines were removed at integration: committed baselines
must all come from one commit (`compare_cli`), and M-08 runs alone (`--metric M-08`). They come
back with the next full `--save-baseline` once M2-11 is measured; until then the six metrics are
informational (`NOT_GATED`).

### M2-11: credit on write, chunks appended in place (ADR-114) — measured at ee97521 (M2-05, below)

What changed after run 3 (measured at ee97521 in the M2-05 section below):

* **Credit separate from acknowledgement.** The daemon writes a session's lines to their chunk
  file every 256 KB of host messages and before every flush, and returns their credit then; it
  acknowledges after the commit, as before. With one store thread a write still waits behind a
  queued commit, so the gain expected is mostly the cheaper commit below; an I/O thread for the
  flushes (M2-11 step 3) is the likely next lever (ADR-114 "Expected gain").
* **Append in place.** A commit flushes the frames appended to the open chunk (one data flush)
  and the WAL; a new chunk file (two flushes and a rename) only every 2 MiB
  (`OPEN_CHUNK_BYTES`, was 64 KiB with a rewrite per publish).
* **CRC slicing-by-8** for chunk checksums; `memchr3` in the session host's OSC scan.
* `stage.store` now writes every 256 KB and prints the commit's parts as: lines, writes, chunk
  files durable, rows, commit. Its two lines (256 KB and 1 MiB commits) stay comparable with
  runs 1–3 in what they carry per commit, not in how.

Left to run: `cargo xtask bench --os windows --metric M-08` three times on fresh reference
instances (the numbers per stage, the spread, then `--save-baseline` for the six metrics).

### M2-05: the search index

The index of output for search (`crates/console-store/src/search.rs`, "Disk") is built while
the store thread is idle, in steps of at most 3 ms or 64 KiB of text, and pauses for 250 ms
after output, so M-08 does not pay for it. `stage.store` indexes everything it wrote afterwards
and prints the index's size in pages (`dbstat`), the size it is counted at, the text indexed
per second, and the median and slowest step.

* **Counted size.** Each indexed row counts 160 bytes plus, per distinct trigram of its text,
  10 bytes plus the trigram's own bytes (13 for ASCII, 19 for three CJK characters): what a
  trigram new to a segment takes (its key, the row's ID, its place in the page index). Merged
  segments hold each key once, so the count stays above the pages.
  `search_tests::the_estimate_is_at_least_what_the_index_takes_on_disk` asserts it for ASCII
  words, base64 and CJK text and prints both numbers.
* **Its share of the budget.** The index may take 20 % of the total budget
  (`INDEX_SHARE_PERCENT`, 800 MB of 4 GB). Past its share it takes its oldest rows out
  (`indexed = 3`; searches read them as text not indexed) and indexes them again, newest first,
  once it is below seven eighths of its share. Retention counts the chunk files plus the index,
  up to its share, against the total: a publish prunes the oldest output to make room, and so
  does the store thread after an index step that took the store past the total (a transaction of
  its own, durable, reported like a commit's pruning). The per-surface budget counts chunk files
  only.
* **Deletion.** `search_tests::deleting_a_full_surface_takes_its_index_out_with_it` deletes the
  output of a full surface (500 MB: 7,629 indexed rows of 64 KiB) and prints the time, and the
  part of it that the index's size bookkeeping takes (one update per row, by trigger).

Measured at ee97521 in the test build (`nextest`, SQLite at `opt-level = 1`), Windows
c6i.2xlarge and linux-arm64 c6g.4xlarge; the sizes are the same on both:

| Text (640 KiB) | Rows | Counted | Pages (`dbstat`) | Counted / pages |
|---|---:|---:|---:|---:|
| ASCII words | 14 | 3,356,435 B | 1,359,872 B | 2.5 |
| base64 | 18 | 5,992,877 B | 1,409,024 B | 4.3 |
| CJK (2,000 characters) | 11 | 4,223,512 B | 2,928,640 B | 1.4 |

Per row and distinct trigram the pages take about 13 bytes for CJK (keys rarely repeat across
rows), 5 for the ASCII words and 2 for base64 (merged segments hold a repeated key once), so
the count is safe and, for repeated text, generous: the index then holds less than its share.

| Deletion of a full surface's output | Windows | linux-arm64 |
|---|---:|---:|
| in all (7,629 indexed rows, one transaction) | 93.2 ms | 107.3 ms |
| of which the size bookkeeping (one update per row) | 6.6 ms | 9.6 ms |

The deletion is about 100 ms in a test build; the per-row size bookkeeping is under a tenth of
it, the rest is FTS5's deletion of each row's entries and the rows themselves. Doing the
bookkeeping once per statement would save at most those 7–10 ms and needs a schema change
(version 7, the triggers), so it is kept per row (lead decision 6: proposal, not done).
**M-08 at ee97521** (run 20261120-180335-34ee, Windows c7i.2xlarge, exclusive, `bench` profile;
the first builder was lost to a spot interruption and the run went again on a new one; the
installed `xtask.exe` of 07:08 predates M-08 in `xtask bench`, so the flood command of
`xtask/src/bench.rs` was run with `remote run` directly):

| Stage | Result |
|---|---|
| pty | 168.2 MB/s |
| host | 48.0 MB/s |
| store, 256 KB commits | 26.9 MB/s; per commit 9.75 ms: lines 1.04, writes 0.43, chunk files durable 4.98, rows 0.06, commit 3.23 ms |
| store, 1 MiB commits | 52.5 MB/s; per commit 19.82 ms |
| index after the 256 KB stage | 1.1 MB in pages (1.8 % of 59.5 MB of chunk files), counted at 10.8 MB, built at 17.8 MB/s in 438 steps: median 4.27 ms, slowest 143.3 ms |
| index after the 1 MiB stage | 1.2 MB in pages (1.9 % of 64.0 MB), counted at 11.6 MB, 18.9 MB/s, 465 steps: median 4.22 ms, slowest 144.7 ms |
| end to end (ingest, p50 of quarters) | 38.5 MB/s (38.1, 39.1, 38.5, 38.5): TARGET NOT met (50) |
| live cell p95, idle / during the flood | 0.38 ms / 0.84 ms (ratio 2.21): TARGET met |
| daemon working set before / peak | 14 / 25 MiB |
| after: lines / first kept / chunk bytes kept | 12,500,001 / 7,153,004 / 487 MB |

The flood's lines repeat their filler, so their index is small (2 % of the text) and counted at
ten times its pages. A step takes a piece of at least one row (64 KiB of text), about 4 ms here.
The slowest steps take about 140 ms. That is either FTS5 merging segments (automerge, and a
crisis merge of a whole level) or a WAL checkpoint at the step's commit. Either way it is how long
a store job that arrives during idle indexing can wait (a fetch of lines, a commit; the indexing
pauses for 250 ms after output, so a flood never meets it). Not fixed here; see the M2-05
report's follow-ups.

### M2-14: chunk files flushed on a thread of their own; idle steps of their own

What changed (ADR-114 decision 7; `consoled::storage`, `console_store::output`, `search.rs`):

* **The flush thread.** A commit prepares its publications on the store thread (lines written,
  new chunks published), the flush thread flushes the frames appended in place, and the store
  thread meanwhile runs the writes, the lines for open writers, and the credit that follow; the
  rows and the acknowledged sequence commit once the flush is done.
* **Idle steps.** FTS5 no longer merges inside the write that adds a segment (`automerge` 0):
  a step of indexing merges at most 32 pages instead, once 16 segments wait (`usermerge` 16,
  crisis merge at 32). The write-ahead log is checkpointed as an idle step of its own at 32
  frames. Upkeep pauses 250 ms after output, checkpoints too: while a session prints, SQLite
  checkpoints inside the commit that takes the log to 256 frames (`wal_autocheckpoint`, 1,000
  before review 1).

**Idle steps**, Windows c7i.2xlarge, after the 256 KB stage (about 60 MB of chunk files):

| Run (commit) | Steps of indexing (pieces or merges): p50 / p99 / slowest | Checkpoints: p50 / p99 / slowest |
|---|---|---|
| ee97521, M2-05 (before) | 4.27 ms / – / 143.3 ms, checkpoints and merges inside | – |
| 20261121-102940-eac7 (1e9e476) | 5.89 / 8.63 / 8.75 ms (424) | 24.8 / 66.1 / 70.8 ms (215) |
| 20261121-110107-8050 (dab3eab) | 5.97 / 8.93 / 12.0 ms (424) | 23.3 / 61.8 / 69.9 ms (215) |
| 20261121-115735-648f (6fb5517), slow volume | 6.03 / 20.6 / 89.3 ms (334) | 24.9 / 254 / 4,438 ms (169) |
| 20261121-140121-551a (9d1f74c, review 1), volume slow after the stage | 5.91 / 8.74 / 15.4 ms (246) | 23.8 / 242 / 6,793 ms (123) |
| 20261121-142946-b6d1 (80c0d97), slow volume | 5.94 / 8.83 / 518 ms (408) | 25.0 / 531 / 12,663 ms (206) |

Steps of indexing are bounded; a checkpoint is two flushes (the log, then the scattered pages
of the database file), about 25 ms on this volume whatever it copies, and as slow as the volume
when it is slow. `search_tests::merges_and_checkpoints_are_steps_of_their_own` shows where the
140 ms came from and keeps it so: in a Windows test build (2 MiB of base64-like text, runs
20261121-095521-eb58 and -100215-ffa1, under the whole test run's load) indexing as before took
up to 0.89–1.05 s per step, with SQLite's checkpoint inside the slowest; with merges inside
writes only up to 0.49–0.58 s; and it asserts that no step of indexing contains a checkpoint
and that FTS5's automerge is off.

**The flood**, Windows c7i.2xlarge, exclusive, `bench` profile, MB/s:

| Run (commit) | pty | host | host's work, one thread: emulator / + lines / + encoding | store, 256 KB | store, 1 MiB | through the store thread | end to end |
|---|---:|---:|---|---:|---:|---:|---:|
| 20261121-100701-9c60 (a329e51) | 169.9 | 47.9 | 124.0 / 86.6 / 78.0 | 20.7 | 52.2 | 83.7 | 3.5 † |
| 20261121-110107-8050 (dab3eab) | 158.2 | 39.8 | 117.2 / 83.2 / 74.5 | 1.7 † | 51.4 | 79.4 | (time out) |
| 20261121-112055-d39f (53778fc), flood first | 162.8 | 48.2 | 121.6 / 84.7 / 76.0 | 2.2 † | 53.4 | 80.2 | 4.0 † |
| 20261121-114048-8857 (172a1d4), flood first | 164.5 | 45.5 | 118.7 / 83.4 / 73.9 | 12.4 † | 3.6 † | 7.8 † | 33.2 |
| 20261121-115735-648f (6fb5517) | 160.5 | 44.9 | 102.6 / 70.9 / 63.8 | 9.0 † | 3.1 † | 5.1 † | 4.6 † |
| 20261121-124745-fc64 (2568a61) | 168.7 | 48.9 | 125.1 / 86.0 / 76.7 | 1.6 † | 4.1 † | 5.1 † | 13.3: quarters 4.8 †, 20.4 †, 45.1, 43.5 |
| 20261121-140121-551a (9d1f74c, review 1) | 169.4 | 49.0 | 123.7 / 86.6 / 76.9 | 21.8 | 34.0 † | 31.2 † | 34.8: quarters 39.7, 40.0, 39.1, 25.5 † |
| 20261121-142946-b6d1 (80c0d97) | 168.9 | 48.3 | 123.2 / 86.6 / 75.7 | 20.7 | 43.4 | 67.1 | 9.7 †: did not finish in 90 s |

† The builder's volume was slow then: chunk-file flushes of about 1 MB took 150–900 ms (the
daemon's slow-commit reports: `flush_ms` up to 913, `commit_ms` up to 1,018), so the store ran at
a few MB/s whatever the code did. A new builder's volume is restored lazily from its image
(`docs/infra/remote.md`, "Hydration at boot": "the volume gives a few MiB/s"), and a write to a
block not restored yet waits for it; four of these runs met that. M-08 cannot be measured
reliably on such a volume.

Where the time goes, on a volume that was not slow:

* **The store is no longer the limit.** Through the store thread it moves 80–84 MB/s (commits
  of about 2.2 MB, the flush thread flushing while writes and credit go on); called in order on
  one thread it moves 20.7–23.8 MB/s at 256 KB commits and 51–53 MB/s at 1 MiB commits.
* **The session host is.** The host stage moves 45–48 MB/s; its own work on one thread is
  74–78 MB/s (the emulator alone 117–124 MB/s; turning its lines into logical lines adds about
  40 % to the emulator's time, their wire encoding about 10 % more), so the rest of the host
  stage's time, about 40 % of it, is the
  pipeline around that work: the pseudoterminal's reader thread (the pseudoterminal alone gives
  160–170 MB/s), framing and the IPC write, and the daemon side's decode.
* **End to end**: run 8857 (the flood first, before the volume slowed) 33.2 MB/s (quarters
  39.9, 32.6, 24.7, 40.9): the client saw a commit every 15.5 ms (p50) of about 590 KB, steps ran
  ahead of the flush thread (10,051 in the first 5 s), and 10 commits took 100–163 ms, most of
  that in committing (the log's flush and SQLite's checkpoint); the third quarter is where
  retention starts removing chunk files. Run fc64, with the final code, began on a slow volume
  that recovered during the flood: its last two quarters ran at 45.1 and 43.5 MB/s, with the
  host stage at 48.9 MB/s alone. With a volume that is not slow the flood runs at 40–45 MB/s,
  close to what the session host gives; M-08's 50 MB/s needs a faster session host.
* **Live cell** during the flood: p95 0.29–0.89 ms against 0.28–0.45 ms idle (all runs).

**Review 1** (commits 9d1f74c and 80c0d97; runs 551a and b6d1 above, both on new builders whose
volume turned slow during the run: chunk-file flushes of 92–179 ms in 551a and up to 2 s in b6d1,
idle checkpoints up to 6.8 and 12.7 s):

* **The first checkpoint after a session printed.** The log now holds at most 256 frames and a
  commit's when output stops (`wal_autocheckpoint` 256): after the 256 KB stage it held 181
  frames, checkpointed in 13.4 ms (551a), and 215 frames in 222 ms on the slow volume (b6d1);
  with SQLite's 1,000 it held 732–993 frames, checkpointed in 99–545 ms (runs d39f, 8857, 648f,
  fc64). The stage's own commits did not get dearer with SQLite's checkpoints four times as
  often: 5.4 ms each (commit), the stage 20.7–21.8 MB/s against 20.7–23.8 before.
* **The flush handle.** Measured directly (`stage_flush_handle`, b6d1): a 64 KiB write through
  the writer's handle while 4 MiB of the file are flushed through a second handle took p50
  9.6 ms (slowest 20.7) when that handle was the writer's duplicated, that is as long as the
  flush (10.0 ms): on Windows a duplicate shares the file object, whose synchronous I/O is
  serialized. With the file opened again the write took p50 0.060 ms (slowest 0.072) and the
  flush the same 11.6 ms. The chunk flush now goes through the file opened again, so the store
  thread's writes no longer wait for the flush thread on Windows. Through the store thread the
  stage moved 67.1 MB/s in b6d1 on a volume already slowing (31.2 in 551a, right after a 6.8 s
  checkpoint); the 79–84 MB/s before were on volumes that were not slow, so the rate is not
  comparable here.
* **End to end** 34.8 MB/s (quarters 39.7, 40.0, 39.1, 25.5; 551a), as before; b6d1's flood
  did not finish in 90 s on its slow volume. M-08 is still limited by the session host, and its
  measurement by the volume (follow-up: an empty data volume for the flood).

### M2-16: where the session host's time goes

Measured with the host's timing counters (`console-host` feature `profile`, `src/profile.rs`,
off in shipped builds) and two new one-thread passes of the host-side stage: the real engine
(`console_session::Engine` fed the captured output, a daemon `Link` in memory that acknowledges
at once) and the daemon's decoding of its frames. Windows c7i.2xlarge, exclusive, `bench`
profile, root volume (no scratch volume yet).

| Run (commit) | host stage | loop feeding the engine | host CPU | engine alone, one thread | its parts alone: emulator / + lines / + encoding | daemon's decoding |
|---|---:|---:|---:|---:|---|---:|
| 20261121-162117-be67 (45ebba2) | 43.7 MB/s | 5,644 of 5,875 ms (22.0 ms/MB) | 1.04 cores | – | 114.9 / 80.9 / 70.9 MB/s | – |
| 20261121-163901-7fdc (c2069b6) | 45.2 MB/s | 5,433 of 5,675 ms (21.2 ms/MB) | 1.03 cores | 49.9 MB/s | 112.6 / 77.9 / 69.5 MB/s | 255 MB/s |
| 20261121-170958-8191 (3e28c02 = 4d01d2e + docs), scratch volume | 62.8 MB/s | 3,865 of 4,085 ms (15.1 ms/MB) | 1.01 cores | 79.8 MB/s | 123.9 / 111.1 / 107.2 MB/s; with the engine's scanning and framing 95.2 | 272 MB/s |
| 20261121-172655-5baf (fbf2a6c), scratch volume | 62.4 MB/s | 3,904 of 4,118 ms (15.2 ms/MB) | 1.04 cores | 86.7 MB/s | 122.7 / 112.9 / 110.5 MB/s; with the engine's scanning and framing 104.1 | 271 MB/s |

* **The loop thread is saturated by the engine**, not by I/O: over the stage it spent 96 % of
  its time feeding the engine, under 4 % waiting for chunks, the daemon, or room in the
  writer's queue (4,966, 17,747, and 2,933 waits; 37, 129, and 60 ms). The pseudoterminal is
  not the limit: the reader spent 92 ms reading and 5,795 ms waiting to hand chunks over (4,964
  reads of 51 KiB on average, 3,907 of them full 64 KiB). Frames averaged 31.4 KiB (8,871 in
  256 MB: one or two per 64 KiB read, the second short). Moving the connection's I/O to a
  thread of its own would gain at most those 4 %.
* **The engine costs more than its parts.** On one thread with nothing else running the real
  engine moves 49.9 MB/s (20.0 ms/MB), its parts measured alone 69.5 MB/s (14.4 ms/MB). In the
  host it costs 21.2 ms/MB, so contention with the pseudoterminal and the daemon adds little.
* **Step 1 (c2069b6): the shown-text tracker** (Prompt level's `Shown`) ran a per-byte state
  machine with a deque push and pop on every byte of output; it now takes the text between
  escape sequences a run at a time (property test against the per-byte rules): feeding 22.0 →
  21.2 ms/MB, host stage 43.7 → 45.2 MB/s.
* **Step 2 (4d01d2e): plain lines straight to their wire form** (printable ASCII, one cell per
  byte, one segment: the text is moved, not copied through the domain's types and back;
  property test that the result equals the general path's). The detour through `LogicalLine`
  (sanitizing and counting each line's characters, validating it, several allocations and two
  copies of its text) cost about 6 ms/MB: feeding 21.2 → 15.1 ms/MB, the engine alone 49.9 →
  79.8 MB/s, the host stage 45.2 → 62.8 MB/s. Scanning and framing as the engine does cost
  1.2 ms/MB over the lines' plain encoding (95.2 against 107.2 MB/s).
* The end-to-end flood of runs be67 and 7fdc met the slow root volume (23.0 MB/s with a 4.8 s
  stall; 4.6 MB/s, not finished in 90 s). Run 8191, the first on a scratch volume
  (`S:\<run>`): **51.4 MB/s** (quarters 50.8, 54.2, 51.4, 49.5), commits every 17.6 ms (p50,
  slowest 61 ms), no warning in the daemon's log, the daemon 0.50 cores, its working set 14 →
  24 MiB, the live cell p95 0.27 ms idle and 0.91 ms during the flood.
* **Step 3 (fbf2a6c): each line encoded once.** Lines are encoded into their message's buffer
  as they join it and the `output` frame is built around them (`host::output_frame`, byte for
  byte the codec's frame, property test), instead of prost measuring every line three more
  times with the whole message: the engine alone 79.8 → 86.7 MB/s, the framed pass 95.2 →
  104.1; the host stage unchanged (62.4, within noise). End to end (5baf) **52.9 MB/s**
  (quarters 52.7, 54.3, 53.1, 51.5).
* **What bounds the end-to-end flood now: the daemon's output credit.** The flood's own session
  host (counters printed by the flood since fbf2a6c) fed its engine 72 % of the 18.9 s and
  waited for the daemon 26 % (5,267 waits, 5.0 s): the 1 MB window (spec §10.3) returns 256 KB
  at a time once the store thread has written those lines (ADR-114), about 19 ms after they
  were sent. More end-to-end headroom needs that round trip shorter (the store thread's order
  of work) or the window or write size changed; the host has about a quarter to spare.
* **The three confirming runs (lead, after the merge; shipped build, no counters; product code of
  main ee62e7c, sent from e1ad835; exclusive c7i.2xlarge, scratch volume):**

  | Run | End to end | pty | host stage | emulator alone | store thread | live cell p95 in the flood |
  |---|---|---|---|---|---|---|
  | 20261121-190930-3379 | 43.7 MB/s | 144.7 | 53.5 | 108.1 | 72.8 | 1.21 ms |
  | 20261121-192248-dc42 | **52.2 MB/s** | 169.2 | 60.8 | 123.4 | 91.2 | 1.02 ms |
  | 20261121-194043-5dc3 | 47.6 MB/s | 163.8 | 58.5 | 119.5 | 77.4 | 1.16 ms |

  Median **47.6 MB/s**, 1 of 3 at or above 50. Every stage moves with the builder, the CPU-only
  emulator included (108–124 MB/s on the same code): a c7i.2xlarge is not one machine, and the
  spread between builders (about 15 %) is wider than the margin. M-08 is at the target on a
  typical builder and about 5 % short in the median; the margin (the credit round trip above, and
  the host's ~25 % between its engine alone and its stage) goes to M3 with Spike S, which meets
  M-08 on Windows and Linux. Baselines are not registered: they come from one full
  `--save-baseline` run at one commit.
* **Linux after M2-16 (lead, 20261121-202401-c99a at ee62e7c; c7g.4xlarge, exclusive, the scratch
  volume's first Linux run: `/dev/nvme1n1`, ext4):** end to end **32.3 MB/s** (quarters 32.3, 31.8,
  32.3, 32.8); pty 53.5, host stage 37.3 (221,698 messages of 1.3 KiB: one per small pty read),
  engine alone 86.8–101.4, store thread 107.4; live cell p95 1.24 ms in the flood; daemon 8 → 14 MiB.
  The Linux limit is the pty reader and per-read framing (M3-07).
* **Running `xtask bench` with the shared binary** (not through `cargo xtask`): the binary takes
  the checkout it was built from unless `CARGO_MANIFEST_DIR` names one (`hygiene::workspace_root`),
  so these runs were sent from M2-16's worktree. Set `$env:CARGO_MANIFEST_DIR` to the checkout's
  `xtask` directory first.

### M3-07: the margin on Windows and Linux

**What sets Linux's ceiling: the pseudoterminal's output processing.** A probe of the Linux
pseudoterminal alone (run 20261122-225846-48e4: a small C program on the reference builder,
kernel 7.0.0-1018-aws, Neoverse-V1, 4 KiB pages; 256 MB of the flood's 80-byte lines written in
64 KiB writes, read in eight ways):

| Reader | MB/s | Reads | Mean read | The writer's CPU |
|---|---:|---:|---:|---|
| blocking 64 KiB reads (twice) | 56.1, 50.8 | 1.20, 1.35 M | 217, 192 B | system time = wall time |
| blocking 4 KiB reads | 53.7 | 1.25 M | 207 B | system time = wall time |
| blocking, then more while `FIONREAD` > 0 | 53.8 | 1.34 M | 193 B | system time = wall time |
| non-blocking, spinning | 50.3 | 1.31 M | 199 B | system time = wall time |
| `poll`, then read | 44.8 | 1.03 M | 252 B | system time = wall time |
| sleep 20 µs after each read | 45.0 | 75 k | 3.4 KiB | system time = wall time |
| sleep 100 µs after each read | 45.6 | 35 k | 7.4 KiB | system time = wall time |
| the terminal's output processing off (`-OPOST`; the program writes CR LF itself) | **464.8** | 17 k | 15.0 KiB | 0.16 s of 0.55 s |

* The program that writes is CPU-bound in the system for the whole run whatever its reader does.
  Each line goes through the line discipline's output processing, which turns the newline into
  CR LF with a write of its own into the pseudoterminal; without that processing the same bytes
  move nine times as fast. Reading less often gives larger reads and a *slower* writer.
* The output processing is part of the program's terminal (spec §5.3, §6.6: a real
  pseudoterminal with the system's line discipline, its modes the program's to change), so
  Console leaves it alone. **For this dataset the Linux reference builder's pseudoterminal moves
  about 50–56 MB/s, and M-08 cannot be faster than that.** The best reader drains it
  continuously. `stage.pty` now prints its reads and the kernel's CPU time
  (`/proc/<pid>/stat`), so every Linux run shows this.

**Steps** (Windows and Linux):

1. **The reader drains the terminal into a queue the loop empties** (`console_host::output`).
   The reader appends what each read returns to a queue of at most 1 MiB
   (`OUTPUT_QUEUE_BYTES`; 128 KiB until step 5), and the loop takes every byte that waits at once
   (and, since step 6, hands them to the engine 64 KiB per turn). The reader never
   waits for the loop while the queue has room, consecutive reads reach the engine as one piece
   (so the engine frames full messages from them), and bytes that arrive while the loop waits
   wake it at once (no delay for interactive output). It replaces a channel of two 64 KiB
   chunks, through which each read was a chunk and, on Linux, a message of its own.
2. **Credit per written message** (ADR-114, "Addendum"). The daemon writes a session's lines,
   and returns their credit, once half a full message (`WRITE_BYTES`, 32 KiB) waits in its
   memory instead of 256 KB. Short interactive output still waits for its flush.
3. **One host message at a time on the daemon's thread.** The daemon's host task yields after
   each reliable message, so another session's keystroke waits for one flood message, not for a
   runtime budget of them.
4. **The host's connection on an I/O thread of its own.** The loop runs on the host's main
   thread, the daemon connection's reader and writer tasks on the runtime's one worker. Before,
   the writer wrote the next frame only between two feeds of the engine, which under a flood
   take the loop's whole time: frames waited in the host's own queue holding credit, and the host
   then waited for credit.
5. **A 1 MiB queue** (was 128 KiB). On Linux the loop, feeding about 85 % of the time, falls
   behind for a few milliseconds now and then; with 128 KiB the reader then waited for room,
   the terminal's buffer filled, and its writer slowed (the probe above). With 1 MiB the
   flood's reader never waited for room (`waits for room` 0 in run 20261123-025559-36a1;
   handing over 0.9 s of 18.0 s, against 2.4 s with 128 KiB). Three confirming Linux runs at
   128 KiB (bdab0a8) gave 50.8, 48.2, 49.6 MB/s (median 49.6; pty 56.8, 53.9, 54.7): end to end
   about 0.9 of the pseudoterminal.

**Measured while the steps went in** (exclusive reference builders, scratch volume, `bench`
profile, a `console-host` with its timing counters; MB/s; live cell p95 idle / during the
flood):

| Run (commit, steps) | pty | host | end to end (quarters) | live cell | the flood's host |
|---|---:|---:|---|---|---|
| Linux day 0 (ee62e7c, before) | 53.5 | 37.3 | 32.3 | 0.12 / 1.24 ms | 221,698 messages of 1.3 KiB in the host stage |
| Linux 20261122-231133-57c5 (185b7ae, 1–2) | 48.6 | 51.1 | **52.5** (53.3, 53.9, 52.4, 50.6) | 0.15 / 3.89 ms | 4.4 M reads of 0.2 KiB; 132,970 frames of 8.2 KiB; feeding 76 %, waiting for credit 15 % |
| Windows 20261122-231810-14d7 (f9bfb93, 1–3) | 163.9 | 60.5 | 48.3 (45.8, 49.3, 48.4, 49.8) | 0.50 / 0.97 ms | 25,447 frames of 42.7 KiB; feeding 71 %, waiting for credit **28 %** |
| Windows 20261122-234657-5abf (25373ca, 1–4) | 171.7 | 62.7 | **61.2** (57.1, 64.5, 62.6, 61.2) | 0.33 / 0.83 ms | feeding 86 %, waiting for credit 13 % |
| Linux 20261123-001323-9af4 (c6a3a82, 1–4) | 58.7 | 47.4 | **54.5** (53.6, 56.0, 55.3, 53.3) | 0.13 / 1.07 ms | 3.9 M reads of 0.3 KiB; 138,351 frames of 7.9 KiB; feeding 84 %, waiting for credit 9 % |

* **Linux end to end is now the pseudoterminal's rate** (the day-0 limit was the host's
  per-read messages: 32 → 52–55 MB/s). The kernel spends 1.00 cores in the system in every
  `stage.pty` (4.2–5.1 s of 4.4–5.3 s). The host stage (the stand-in daemon acknowledges
  every message at once, so the loop is rarely busy and messages stay small, 2–3 KiB) is a
  little below the pseudoterminal since step 4: every frame crosses to the I/O thread.
* **Windows end to end follows the host stage** once the host's frames no longer wait for the
  engine (step 4): 48.3 → 61.2 MB/s, the host waiting for credit 28 → 13 % of the flood. The
  store thread's part of the credit round trip (`stage.store through the store thread`, the host
  instant within its 1 MB window) is p50 7.8–12.6 ms, about the window's worth at the stage's
  rate, and up to 21–31 ms when writes wait behind a commit (the SQLite commit and a new chunk
  file's publish run on the store thread).
* **The live cell.** Its p95 during the flood is 20–50 times below M-08's bound (M-03 × 2, 40
  ms, less a frame: 23.3 ms) on both. Within twice its idle p95: Windows 1.94 and 2.54 times,
  Linux 8 times (it was 10 at day 0, 26 before step 3; 10–11 with step 5: 1.25–1.69 ms against
  0.60–0.74 ms at 128 KiB, until step 6, below). On Linux the idle p95 is 0.13 ms, so
  twice is 0.26 ms, and the daemon's one thread decodes, converts, and plans 50 MB/s of flood
  meanwhile: each of the keystroke's two passes through the daemon can wait for one flood
  message (step 3), and its p50 doubles (0.11 → 0.24 ms).

**The confirming runs** (`cargo xtask bench --os <os> --metric M-08`: the shipped build without
counters, exclusive reference builders, scratch volume; at 56a7044, steps 1–5; MB/s; the end
to end figure is the run's overall rate, its quarters beside it):

| OS, builder | Run | End to end (quarters) | pty | host | store thread | live cell p95 idle / flood |
|---|---|---|---:|---:|---:|---|
| Windows c7i.2xlarge | 20261123-032131-100b | 55.1 (52.4, 57.2, 55.5, 55.7) | 162.7 | 66.5 | 76.1 | 0.45 / 1.16 ms (2.6 ×) |
| Windows c7i.2xlarge | 20261123-033548-ff8f | 56.9 (54.2, 59.4, 57.1, 57.2) | 163.2 | 67.6 | 76.0 | 0.41 / 0.95 ms (2.3 ×) |
| Windows c7i.2xlarge | 20261123-034940-20bc | 54.2 (51.3, 55.1, 54.8, 55.9) | 161.9 | 66.4 | 72.5 | 0.55 / 1.22 ms (2.2 ×) |
| Linux c7g.4xlarge | 20261123-030331-d038 | 51.9 (52.4, 51.5, 54.0, 50.0) | 59.7 | 52.4 | 99.9 | 0.12 / 1.34 ms (11.3 ×) |
| Linux c7g.4xlarge | 20261123-030840-ee3a | 57.5 (57.5, 57.8, 58.2, 56.6) | 53.9 | 48.7 | 100.2 | 0.12 / 1.25 ms (10.3 ×) |
| Linux c7g.4xlarge | 20261123-031316-087e | 48.7 (48.7, 50.3, 49.7, 46.5) | 51.0 | 52.0 | 103.6 | 0.16 / 1.69 ms (10.6 ×) |

**Medians: Windows 55.1 MB/s (target 55), Linux 51.9 MB/s (target 50).** Before step 5, at
bdab0a8 (128 KiB queue): Windows 60.3, 57.9, 57.4 (median 57.9; runs 20261123-013632-c882,
-015254-41c1, -021502-4ab1), Linux 50.8, 48.2, 49.6 (median 49.6; -023402-8c50, -023911-852b,
-024941-7b7f). The six runs of a set came from different builders, whose spread (about 10 %,
the CPU-only stages too) is wider than the steps' differences on Windows: the engine alone, one
thread, no I/O (code the two sets share) ran at 88.1, 81.5, 86.8 MB/s on the first set's
builders and 79.8, 81.5, 78.2 on the second's, 7 % slower, about what Windows end to end lost
(58.5 → 55.4 on average) while its host stage rose (62–64 → 66–68, full 64 KiB messages).

* **What bounds each now.** Windows: the session host's engine (the host stage, 62–68 MB/s;
  its loop feeds the engine 86 % of the flood); the store thread moves 72–81 MB/s. Linux: the
  pseudoterminal (51–60 MB/s, the kernel CPU-bound in the system); end to end is 0.87–1.07 of
  the pseudoterminal stage measured on the same builder (the stage is 256 MB at the start, the
  flood 1 GB after it). The live cell meets M-08's bound (23.3 ms) 14–25 times over, and not
  the brief's "within twice its idle p95" (see above).
* **Baselines:** none committed. M-08 runs alone, and committed baselines must all come from one
  commit (`compare_cli`); the candidates are in each run's `criterion/console-baseline`.

**The review round** (546609f; the confirming runs above, at 56a7044, are superseded by those
below).

6. **At most 64 KiB of output per turn of the loop** (`FEED_BYTES` in `console_host`). The loop
   took up to 1 MiB from the queue and handed all of it to the engine in one turn, so a turn
   could hold Ctrl-C, input, the daemon's credit and acknowledgements, and a due screen update
   behind a megabyte of output. Each turn now hands the engine at most one of the reader's
   largest reads; the rest waits for the next turn, which a `yield_now` branch of the loop's
   `select!` starts after any other branch that is ready. The host's raw read-ahead stays
   bounded: 1 MiB in the queue, 1 MiB in the piece the loop took, of which 64 KiB is scanned
   into the engine (the crate documentation of `console_host`, "Output read ahead").

The `profile` counters give the longest turn, from what woke the loop to its next wait, and the
longest turn that fed output (MB/s; live cell p95 idle / during the flood):

| Run (commit) | End to end (quarters) | Live cell | Longest feeding turn | Longest turn |
|---|---|---|---:|---:|
| Linux 20261123-053437-7308 (4b6faae) | 51.2 (51.9, 52.1, 51.4, 49.5) | 0.13 / 0.56 ms (4.2 ×) | | 2.52 ms (host stage 2.44) |
| Windows 20261123-053915-1d10 (4b6faae) | 57.7 (55.8, 58.2, 59.1, 57.8) | 0.51 / 0.90 ms (1.8 ×) | | 13.73 ms (host stage 41.85) |
| Windows 20261123-055431-ccd8 (546609f) | 58.9 (60.3, 59.2, 56.7, 59.5) | 0.43 / 0.85 ms (2.0 ×) | 7.63 ms (host stage 3.05) | 13.88 ms (host stage 39.49) |

(At 4b6faae the counter covered every turn, and took a turn's wake with the turn before.)

* **The turn time.** A turn that feeds hands the engine at most 64 KiB: about 1 ms at the
  engine's 60–70 MB/s. In the Windows flood the loop fed for 14.3 s over 20,916 turns (0.68 ms
  a turn), and its longest feeding turn took 7.6 ms (3.1 ms in the host stage); on Linux no
  turn of any kind took more than 2.5 ms. The longest Windows turns, 13.9 ms in the flood and
  39.5 ms in the host stage, fed no output; the counter covers every turn, the kernel's start
  included, and does not say which they were. 64 KiB costs no throughput (below), so no larger
  part is needed.
* **The Linux live cell.** Step 5 doubled its flood p95 (0.60–0.74 ms at 128 KiB, 1.25–1.69 ms
  at 56a7044): the loop took a megabyte at a time, and the flood's messages grew (7.3 KiB on
  average in run 20261123-025559-36a1). With step 6 they are 4.8 KiB, a keystroke waits behind
  one of them on the daemon's thread (step 3), and the flood p95 is 0.58–0.71 ms in the confirming runs below (0.56 ms in the dev run): lower than at 128
  KiB, still 4.6–5.5 times the idle p95.

**M-04 through a session host, before and after** (`cargo xtask bench --os <os> --metric
M-04.host`; exclusive reference builders; before = b3314bb, the branch's base on main; after =
546609f; p50 / p95 µs):

| OS | Metric | Before | After | p95 change |
|---|---|---|---|---:|
| linux-arm64 | `M-04.host.console_share` | 51.4 / 67.5 | 57.3 / 71.6 | +6 % |
| linux-arm64 | `M-04.host.input_to_pty_written` | 24.4 / 31.6 | 28.5 / 36.5 | +15 % |
| linux-arm64 | `M-04.host.pty_read_to_screen` | 26.8 / 37.4 | 26.5 / 37.6 | +1 % |
| windows | `M-04.host.console_share` | 109.0 / 139.6 | 161.4 / 234.5 | +68 % |
| windows | `M-04.host.input_to_pty_written` | 49.7 / 70.8 | 94.6 / 131.8 | +86 % |
| windows | `M-04.host.pty_read_to_screen` | 52.5 / 74.0 | 84.8 / 110.5 | +49 % |

Runs 20261123-061016-9988 and -063017-6954 (Linux; the gate called both incomparable with the
committed baselines, taken on kernel 7.0.0-1017-aws, the builders now run 1018),
-061401-99dc and -063416-1a78 (Windows; both pass the gate against the committed baselines,
290.9 / 157.4 / 125.0 µs).

* **What it costs.** Step 4 puts the daemon connection's reader and writer on the runtime's
  worker thread and the loop on the main thread, so a keystroke crosses one more thread on its
  way in and its echo one more on its way out. On Linux that costs about 4 µs (the input hop's
  p50); on the Windows builder 30–60 µs a hop, and Console's share of a keystroke grows by 95
  µs at p95, to 0.23 ms.
* **Why it stays.** 0.23 ms is a quarter of M-04's budget (p95 ≤ 1 ms), the 95 µs half a
  percent of M-03's 20 ms, and the Windows M-08 target needs the I/O thread: before step 4
  the host waited for credit 28 % of the flood (48 MB/s). A way to have both, for later: run the loop as a task of the runtime,
  so that the worker that reads a frame also runs the loop it wakes.

**The confirming runs at 546609f** (as above: the shipped build, exclusive reference builders,
scratch volume; MB/s):

| OS, builder | Run | End to end (quarters) | pty | host | store thread | live cell p95 idle / flood |
|---|---|---|---:|---:|---:|---|
| Windows c7i.2xlarge | 20261123-064809-f17f | 63.9 (64.6, 65.7, 63.1, 62.4) | 170.8 | 72.8 | 81.0 | 0.25 / 0.71 ms (2.8 ×) |
| Windows c7i.2xlarge | 20261123-070156-2f6b | 59.0 (57.2, 57.8, 60.0, 61.2) | 165.0 | 68.0 | 78.6 | 0.46 / 0.82 ms (1.8 ×) |
| Windows c7i.2xlarge | 20261123-071532-05fd | 62.9 (61.7, 63.8, 63.7, 62.3) | 170.2 | 70.2 | 78.7 | 0.27 / 0.67 ms (2.5 ×) |
| Linux c7g.4xlarge | 20261123-073113-205b | 50.5 (50.5, 50.9, 50.2, 50.2) | 50.2 | 47.7 | 99.5 | 0.13 / 0.65 ms (4.8 ×) |
| Linux c7g.4xlarge | 20261123-074016-d175 | 54.9 (55.1, 56.4, 55.5, 52.8) | 56.3 | 52.7 | 101.3 | 0.13 / 0.58 ms (4.6 ×) |
| Linux c7g.4xlarge | 20261123-074633-df02 | 52.5 (51.4, 53.3, 53.9, 51.6) | 49.0 | 49.5 | 97.7 | 0.13 / 0.71 ms (5.5 ×) |

**Medians at 546609f: Windows 62.9 MB/s (target 55), Linux 52.5 MB/s (target 50).**
Windows end to end follows the host stage (68–73 MB/s). Linux end to end is 0.98–1.07 of
the pseudoterminal stage on the same builder (49–56 MB/s, the kernel CPU-bound in the system).
The live cell's flood p95 is 0.67–0.82 ms on Windows (1.8–2.8 times idle) and 0.58–0.71 ms on
Linux (4.6–5.5 times): M-08's bound (23.3 ms) met 30 times over, "within twice its idle p95"
not, which is left to the follow-up that takes host messages' decoding off the daemon's one
thread.

### M3-17: Spike S (scale), and M-08 at its final commit

Spike S's measurements are in `docs/progress/spikes/S.md`: M-06 in the window (the frame timer of
`console-ui` feature `profile`, `apps/console/tests/scale.rs`), the document model's frame, the
snapshot and fetch latency by distance on 10,000 cells, and M-10, pruning and IPC volume with 20
surfaces of 250 MB (`benchmarks/tests/scale.rs`, feature `flood`), run like M-08:

```text
xtask remote run --os <os> --exclusive --instance-type <reference> --scratch-volume 40 \
    --direct-nextest --prepare "build --profile bench -p consoled -p console-host" -- \
    nextest run --cargo-profile bench --config-file apps/console/tests/scenarios.nextest.toml \
    -p console-benchmarks --features console-benchmarks/flood --test scale --no-capture
```

None of them is gated; the scale test fails only on its functional checks (every line, the
budgets, a viewport of the oldest runs within 100 ms, memory within §10.3).

**M-08 at M3-17's final code commit (0a80869a, after the review's fixes and main merged)**,
`cargo xtask bench --os <os> --metric M-08 --save-baseline` (the shipped build, exclusive
reference builders, scratch volume):

| OS, builder | Run | End to end (quarters) | pty | host | store thread | live cell p95 idle / flood | Daemon |
|---|---|---|---:|---:|---:|---|---|
| Linux c7g.4xlarge | 20261123-192927-3d86 | 58.1 (56.9, 58.7, 58.8, 58.1) | 55.3 | 54.5 | 96.8 | 0.13 / 0.72 ms (5.5 ×) | 8 → 15 MiB |
| Windows c7i.2xlarge | 20261123-211931-20ea | 58.3 (57.9, 60.0, 57.9, 57.6) | 154.4 | 62.6 | 76.2 | 0.46 / 0.88 ms (1.9 ×) | 15 → 24 MiB |

Both meet M-08's 50 MB/s. The first runs, at 6219e46f, gave Linux 56.9 (20261123-152858-468f)
and Windows **49.2** MB/s (20261123-163329-1acc): that Windows builder was slower in every
stage, the pinned ConPTY alone 136.1 against 154.4 MB/s here and 162–172 in M3-07's runs, so
the second Windows run on a fresh builder confirms it was the builder. M3-17 does not change
this path (it changes the window's document view and frame). The live cell's flood p95 is
within twice its idle p95 on Windows in this run (1.9 ×) and not on Linux (5.5 ×), as M3-07
left it for the follow-up package.

**Baselines from one commit.** Every committed baseline of both platforms was measured at
0a80869a: `xtask bench --os <os> --save-baseline` (codec, endpoint, session host, M-05,
emulator, and its end-to-end M-05 part) and `--metric M-08`. Runs: Linux
`20261123-193459-c04c` (17) and `-193829-7f39` (end-to-end M-05, 4), run ID `bench-1795462498`,
and `-192927-3d86` (M-08, 6); Windows `20261123-194825-c634` (16) and `-201805-3e6e`
(end-to-end M-05, 3: its first two builders were lost to spot interruptions and the local
watcher was stopped for low memory, so its baselines were copied from the run's results in the
farm's bucket), run ID `bench-1795463304`, and `-211931-20ea` (M-08, 6).

**Windows M-05 end to end is over its bound at p95** (spec §1.5: p95 ≤ 15 ms; the regression
gate lists these three as informational, `NOT_GATED`):

| Metric | p50 | p95 (selected repeat) | p95 of the three repeats | First measurement p50 / p95 |
|---|---:|---:|---|---|
| `M-05.e2e.pwsh` | 4.55 ms | **15.74 ms** | 15.7, 21.7, 9.9 | 4.72 / 5.71 ms |
| `M-05.e2e.winps` | 4.96 ms | 12.08 ms | 15.8, 12.1, 10.4 | 4.90 / 5.79 ms |
| `M-05.e2e.gitbash` | 4.09 ms | **22.56 ms** | 121.4 (first repeat, p50 9.3), 16.8, 22.6 | 4.30 / 5.24 ms |

The median is where the first measurement ("M-05 end to end (Windows)" below: 5c83bc1 and
2e34b6f, a Xeon 8375C builder) put it, 4–5 ms; the p95 of 40 submits is set by two or three
submits of 10–25 ms in each repeat (in Git Bash's first repeat also by a slow start). The
6219e46f baselines showed the same tail (pwsh 17.8, winps 14.2, gitbash 10.3 ms p95). Linux at
the same commit is well within (bash 8.30, zsh 7.35, pwsh 7.51, fish 4.24 ms p95). Why: not
established. Nothing in M3-17 is on the submit path (client request, daemon, session host,
kernel); the candidates are a change merged from main since the first measurement and the
Windows builders' scheduling noise for single samples (both runs were on Xeon 8488C builders).
A package that owns the submit path should bisect the tail with `--metric M-05.e2e` across
main's commits since 5c83bc1.

The Windows session host latencies (`M-04.host.*`, informational on Windows: 20 % spread)
are 40–48 % above the 6219e46f baselines (console_share p95 260 against 179 µs); the
emulator throughput (`vt.throughput.*`, informational) 5–9 % below. Linux's gated metrics
are within 6 % of their 6219e46f baselines; of the informational ones `M-05.pwsh` is 23 %
slower (its spread 20.6 %) and `M-04.ipc.ping.blocking` 11 %.

### M3-19: the daemon on worker threads; M-05 end to end; fish's run end

**Windows M-05 end to end: the cause of the tail.** Not a commit between M3-07's and M3-17's
baselines: the first Windows baselines (47583d87, 2026-11-20) already had repeats with p95
18.0 ms and single samples of 21.5 ms; a bisect would have compared noise. A diagnostic
scenario (PowerShell 7, 60 timed submits per block, each split into submit → reply, which is
the store's commit of the queued run, and reply → start) on the reference builder (run
`20261124-010527-05fb`, c7i.2xlarge, exclusive, `bench`) put every slow submit in the commit;
the start after it took 0.7–1.3 ms each time:

| Store on | Pause after idle | p50 | p95 | max |
|---|---|---:|---:|---:|
| root volume (`%TEMP%`, as `xtask bench` ran it) | 250 ms | 5.37 / 5.22 ms | 87.0 / 17.6 ms | 137.8 / 35.7 ms |
| root volume | 600 ms | 9.93 / 9.85 ms | 24.3 / 11.0 ms | 6,626 / 31.6 ms |
| scratch volume | 250 ms | 4.37 / 4.31 ms | 16.5 / 7.1 ms | 19.7 / 37.5 ms |
| scratch volume | 600 ms | 5.68 / 5.42 ms | 7.6 / 7.3 ms | 8.0 / 8.3 ms |

(two blocks each, in the order 250, 600, 250, 600.) Two causes:

1. **The volume.** A new builder's root volume is restored lazily from its image; a store's
   commits that meet blocks not restored yet took up to 140 ms (and once 6.6 s), as M2-14 found
   for the flood's chunk files. On a scratch volume the same code has no such tail. The
   end-to-end scenario now keeps its stores on the scratch volume when the run has one
   (`CONSOLE_SCRATCH_DIR`, as the flood and Spike S do), and `xtask bench` asks for one
   (`--scratch-volume 5`; takes effect when the shared `xtask` is rebuilt from main).
2. **The store's upkeep.** The store thread checkpointed its write-ahead log and indexed output
   250 ms (`INDEX_PAUSE`) after the last output. A command submitted then (the scenario waits
   250 ms after the kernel is idle) waited for the checkpoint in progress, which flushes the
   database file. Moving the checkpoint to 2 s after the last job (run
   `20261124-012700-f353`) made it worse: SQLite's own checkpoint at 256 frames then ran inside
   every ninth submit's commit (p95 17.9–21.1 ms). The checkpoint now comes 50 ms after the
   output (`CHECKPOINT_PAUSE`), while the command's output settles and before anyone submits
   the next; indexing still waits 250 ms (its steps flush nothing). During a flood output never
   pauses 50 ms, so the flood still checkpoints only inside SQLite's commits.

**After the fix** (run `20261124-015049-de95` at a920d189: reference builder, scratch volume,
`bench`; the same scenario: 250 ms pause p50/p95/max 4.40/4.78/4.92 and 4.32/4.60/4.79 ms;
600 ms 5.63/7.32/7.41 and 5.64/7.55/8.56 ms):

| Metric | p95 of the three repeats | Selected p95 | p50 |
|---|---|---:|---:|
| `M-05.e2e.pwsh` | 4.89, 4.57, 4.57 ms | **4.57 ms** | 4.31 ms |
| `M-05.e2e.winps` | 8.82, 4.88, 4.99 ms | **4.99 ms** | 4.70 ms |
| `M-05.e2e.gitbash` | 4.58, 4.84, 5.02 ms | **4.84 ms** | 4.63 ms |

All within 15 ms (before: 15.7, 12.1, 22.6 ms).

**fish: the run's end.** A fish run ended 1.013 s after its submit through the daemon (M3-05),
15 ms at the host with a daemon that acknowledged at once. The cause is in the session host's
engine: a read that holds a run's last line and the prompt after it stops at the line's message
(the engine takes no more of the read while a message waits to be sent), and the prompt's input
marker, which ends the run, was taken only when something next woke the host: the daemon's
acknowledgement and credit, which `consoled` returns with its next flush (`FLUSH_INTERVAL`,
1 s). With a test daemon that holds both, the run ended after 2.02 s (the prompt's draw limit).
`Engine::next_deadline` now asks for a tick at once while output waits that may be taken: 11–25
ms at the host with acknowledgements held (`console-host::prompt`
`a_fish_run_ends_promptly_with_fish_s_own_prompt`), and through the daemon median 15.6 ms (debug
build, Linux builder, `m05_e2e_fish`, run `20261124-005835-afa5`; the diagnosis with the
acknowledgements held, before the fix: run `20261124-003702-6722`).

**The daemon on worker threads (ADR-118).** Host messages are read, decoded and converted on the
runtime's worker threads, outside the hub's lock; the hub plans them under it. Three
configurations were measured with M-08 (`cargo xtask bench --metric M-08`, exclusive reference
builders, scratch volume; MB/s; live cell p95 idle / during the flood):

| Daemon | OS | Run | End to end | Host stage | End to end / host | Live cell |
|---|---|---|---:|---:|---:|---|
| four workers, a yield after each host message (eb1d8f91) | Linux | `20261124-032524-77ca` | 48.3 | 51.1 | 0.95 | 0.16 / 0.42 ms (2.7 ×) |
| | Linux | `-033159-e45e` | 52.0 | 51.9 | 1.00 | 0.15 / 0.46 ms (3.2 ×) |
| | Linux | `-033655-625d` | 50.1 | 55.0 | 0.91 | 0.19 / 0.48 ms (2.5 ×) |
| | Windows | `-034210-bc75` | **52.6** | 65.1 | 0.81 | 0.58 / 0.86 ms (1.5 ×) |
| | Windows | `-035700-8ef5` | **53.7** | 68.7 | 0.78 | 0.50 / 0.84 ms (1.7 ×) |
| one thread, as before (experiment, 42470a74) | Windows | `-041231-b503` | 62.2 | 72.8 | 0.85 | 0.28 / 0.66 ms (2.3 ×) |
| two workers, no yield (experiment, fd22ae75) | Windows | `-042851-a328` | 59.1 | 61.2 | 0.97 | 0.55 / 0.68 ms (1.2 ×) |

With four workers and the yield after each message that the one thread needed, Windows kept
only 0.8 of what its host stage gives; with two workers and a host's messages handled back to
back (the runtime's budget still makes the task yield after a batch), the daemon keeps up with
the host stage: two workers, back to back (bdcff0bc), is what Windows ships.

**M-08 at M3-19's final code (bdcff0bc)**, three fresh exclusive runs per OS, the first with
`--save-baseline`:

| OS, builder | Run | End to end (quarters) | pty | host | live cell p95 idle / flood |
|---|---|---|---:|---:|---|
| Linux c7g.4xlarge | `20261124-045520-7772` | 63.6 (62.0, 63.4, 64.3, 64.9) | 48.6 | 55.0 | 0.12 / 0.49 ms (3.9 ×) |
| Linux c7g.4xlarge | `20261124-045957-44d3` | 49.4 (48.7, 49.3, 49.8, 49.7) | 56.8 | 57.1 | 0.13 / 0.52 ms (3.9 ×) |
| Linux c7g.4xlarge | `20261124-050443-b9fe` | 49.3 (49.3, 48.4, 49.1, 50.5) | 53.9 | 49.1 | 0.13 / 0.57 ms (4.5 ×) |
| Windows c7i.2xlarge | `20261124-051947-2688` | 57.7 (57.4, 57.7, 57.0, 58.6) | 156.4 | 64.3 | 0.56 / 0.73 ms (1.3 ×) |
| Windows c7i.2xlarge | `20261124-053507-197a` | 59.9 (57.1, 60.6, 61.9, 60.2) | 166.0 | 68.4 | 0.35 / 0.63 ms (1.8 ×) |
| Windows c7i.2xlarge | `20261124-055001-9faf` | 56.2 (54.7, 58.0, 56.9, 55.2) | 159.8 | 67.9 | 0.57 / 0.80 ms (1.4 ×) |

* **Windows: median 57.7 MB/s (target 55); the live cell within twice its idle p95 in every
  run (1.3–1.8 ×; M3-07: 1.8–2.8 ×).** Its idle p95 is higher than on one thread (0.35–0.57
  against 0.25–0.46 ms in M3-07 and M3-17), likely the hand-offs between threads.
* **Linux: median 49.4 MB/s (target 50), not met.** M3-07's three runs were 50.5, 54.9 and
  52.5 and M3-17's 58.1, at 0.98–1.07 of the pseudoterminal stage and 1.04–1.07 of the host
  stage; here two runs are at 0.87–0.91 of the pseudoterminal and 0.87–1.00 of the host stage,
  and one at 1.31 and 1.16. With the four-worker runs above, the six multi-thread runs have a
  median of 49.8 against the one thread's 54.9 (five runs): the worker threads likely cost the
  Linux flood about 5–10 %, within the builders' spread, and not separated further.
* **The Linux live cell: 3.9–4.5 × its idle p95, not met.** Its flood p95 fell from 0.58–0.72 ms
  (M3-07, M3-17) to 0.49–0.57 ms, and its idle p95 is 0.12–0.13 ms. The key no longer waits for
  a flood message's decoding, but it still passes the daemon twice, the session host's I/O
  thread and loop, and the client, each a thread woken on a machine the flood keeps busy (the
  kernel alone takes a core in the system); not separated hop by hop, as `M-04.host` measures
  the hops without a flood. M-08's bound (M-03 × 2, 23.3 ms) is met 40 times over.
* The daemon's peak working set during the flood: 19–21 MiB (16 MiB at 0a80869a): the second
  worker's stack and buffers.

**The threads per platform (the lead's decision after these runs; ADR-118).** Linux keeps the
one-thread daemon (a current-thread runtime, a host task yielding after each message, as at
M3-07); Windows keeps two workers. `console-platform` `ipc::SERVER_THREADS`; Windows' code path
is the one measured above, so its runs and baselines stay those of bdcff0bc. **Linux M-08 at
96983775**, three fresh exclusive runs, the first with `--save-baseline`:

| OS, builder | Run | End to end (quarters) | pty | host | live cell p95 idle / flood |
|---|---|---|---:|---:|---|
| Linux c7g.4xlarge | `20261124-083035-c1fc` | 54.4 (55.0, 53.8, 54.1, 54.8) | 55.4 | 60.9 | 0.14 / 0.76 ms (5.6 ×) |
| Linux c7g.4xlarge | `20261124-083603-bb72` | 52.1 (52.0, 51.7, 52.1, 52.5) | 53.0 | 50.2 | 0.17 / 0.76 ms (4.6 ×) |
| Linux c7g.4xlarge | `20261124-084112-0662` | 53.1 (54.1, 53.8, 52.4, 52.2) | 53.0 | 50.9 | 0.15 / 0.68 ms (4.5 ×) |

**Median 53.1 MB/s (target 50), end to end 0.98–1.00 of the pseudoterminal stage, as at M3-07.**
The live cell's flood p95 is back at 0.68–0.76 ms, 4.5–5.6 times idle (with two workers
0.49–0.57 ms, 3.9–4.5 ×): not within twice idle on Linux; M-08's bound (23.3 ms) is met 30 times
over. The daemon's peak working set is back at 15–16 MiB.

**Under twenty floods** (`benchmarks/tests/scale.rs`, run `20261124-065902-b2ad` at 38b87cd4,
c7g.4xlarge, scratch volume): the window stand-in's fetches waited p50 222 ms, p95 247 ms (Spike
S: 220 / 243 ms). The worker threads did not change it, because the daemon's thread was not
the cause: a fetch of output lines is a read on the store thread, queued in order behind every
write before it (`seam.rs`, `hub/serving.rs` `fetch_output`; up to `JOB_QUEUE` = 64 jobs), and
the twenty floods together move 27.7 MB/s, the store stage's own rate (25.4 MB/s at this
commit size): the store thread is the bottleneck and its queue stays full. A read beside the
store thread (SQLite's write-ahead log allows readers) for lines already durable would take the
fetch out of that queue; not in this package. Windows not re-run (same path). `Document::apply`
at 10,000 cells: p95 1.84, 1.31, 1.24 and 1.15 µs for a command appended, a run started, lines
grown and a run finished, against 1.58, 1.16, 1.11 and 1.02 µs at 1,000 (flat, `TARGET met`);
`Document::cell` 0.02 µs (Spike S: 12 µs).

**Baselines, one commit per platform.** Linux's were measured at 96983775 (one thread):
`20261124-084627-b936` (17) and `-084954-143c` (end-to-end M-05, 4), run ID `bench-1795509986`,
and `-083035-c1fc` (M-08, 6). Windows' at bdcff0bc, whose Windows code path 96983775 keeps
unchanged: `20261124-060455-65ee` (16), run ID
`bench-1795500294`, `-051947-2688` (M-08, 6), and `-063840-70e7` (end-to-end M-05, 3, run ID
`bench-m319e2e`). The Windows end-to-end part of `-061748-a4d8` ran on the root volume (the
shared `xtask` predates `--scratch-volume` for it) and its first repeats had p95 of 255 ms to
1.1 s; its scenarios were run again with `xtask remote run … --scratch-volume 5` and the same
nextest command (`-063840-70e7`), and those baselines were committed.

Against 0a80869a's baselines: Windows end to end p95 PowerShell 7 3.73 ms (15.74), Windows
PowerShell 5.87 ms (12.08), Git Bash 5.23 ms (22.56); Linux (96983775) bash 8.21 (8.30), zsh
7.21 (7.35), PowerShell 4.79 (7.51), **fish 6.63 ms (4.24, + 57 %; p50 6.33 against 4.04)**:
fish now draws its prompt between the markers (so that a session fallen back to Raw shows it),
and the run's start comes 2.3 ms later, with workers and on one thread alike; not separated
further, within the 15 ms bound. Windows `M-07.ipc.connect` p95 + 15 % (110 µs, informational):
a new connection now goes from the accept loop to a worker (Linux on one thread: + 4 %). The
Windows session host's latencies (`M-04.host.*`) are 13–19 % lower and the codec 1–7 % slower
(its code unchanged); Linux's codec and emulator within 2 % except `encode.lines64k` (5 %
faster), M-08 flood 54.1 against 58.1 MB/s (the builder's: end to end 0.98 of its
pseudoterminal).

## Noise and gating

Three runs of the unchanged build on fresh reference instances. Spread = (max - min) / median of
the gate value (p50 for codec and throughput, p95 for latencies; a run's value is the repeat with
the median gate value of its three repeats). A metric with a spread of 7 % or more is
**informational**: measured and compared, a regression is printed (`INFO (not gated)`) and does
not fail. The table is `NOT_GATED` in `benchmarks/src/suite.rs` and is marked in every baseline.
The three-run spread proved too optimistic for two Linux metrics: `M-04.codec.encode.screen50`
(six runs, 11.5 %) and `M-04.host.input_to_pty_written` (five runs, 39 %) were added after an
unchanged run failed on them.

### linux-arm64, c7g.4xlarge

| Metric | Gate | Unit | run 1 | run 2 | run 3 | Spread |
|---|---|---|---:|---:|---:|---:|
| M-04.codec.decode.key | p50 | ns/msg | 324.9 | 321.5 | 320.3 | 1.4 % |
| M-04.codec.decode.lines64k | p50 | ns/msg | 3.452e+05 | 3.413e+05 | 3.422e+05 | 1.1 % |
| M-04.codec.decode.screen50 | p50 | ns/msg | 8.72e+04 | 8.53e+04 | 8.707e+04 | 2.2 % |
| M-04.codec.encode.key | p50 | ns/msg | 186 | 186.3 | 186.4 | 0.2 % |
| M-04.codec.encode.lines64k | p50 | ns/msg | 2.177e+05 | 2.304e+05 | 2.265e+05 | 5.6 % |
| M-04.codec.encode.screen50 | p50 | ns/msg | 4.37e+04 | 4.148e+04 | 4.156e+04 | 5.3 % |
| M-04.host.console_share | p95 | ns | 5.806e+04 | 5.417e+04 | 5.857e+04 | 7.6 % |
| M-04.host.input_to_pty_written | p95 | ns | 2.816e+04 | 2.86e+04 | 2.8e+04 | 2.1 % |
| M-04.host.pty_read_to_screen | p95 | ns | 3.155e+04 | 2.84e+04 | 3.122e+04 | 10.1 % |
| M-04.ipc.ping.async | p95 | ns/roundtrip | 1.431e+04 | 1.289e+04 | 1.244e+04 | 14.5 % |
| M-04.ipc.ping.blocking | p95 | ns/roundtrip | 1.472e+04 | 1.505e+04 | 1.382e+04 | 8.3 % |
| M-05.bash | p95 | ns | 1.727e+06 | 1.61e+06 | 1.668e+06 | 7.0 % |
| M-05.pwsh | p95 | ns | 5.421e+05 | 5.724e+05 | 4.606e+05 | 20.6 % |
| M-07.ipc.connect | p95 | ns/connect | 1.221e+05 | 1.093e+05 | 1.308e+05 | 17.6 % |
| vt.throughput.plain | p50 | MiB/s | 43.07 | 44.55 | 44.3 | 3.3 % |
| vt.throughput.sgr | p50 | MiB/s | 30.61 | 31.43 | 30.95 | 2.7 % |
| vt.throughput.tui | p50 | MiB/s | 64.86 | 65 | 64.26 | 1.1 % |

### windows, c7i.2xlarge

| Metric | Gate | Unit | run 1 | run 2 | run 3 | Spread |
|---|---|---|---:|---:|---:|---:|
| M-04.codec.decode.key | p50 | ns/msg | 360.8 | 368.4 | 369.9 | 2.5 % |
| M-04.codec.decode.lines64k | p50 | ns/msg | 2.845e+05 | 2.889e+05 | 2.611e+05 | 9.8 % |
| M-04.codec.decode.screen50 | p50 | ns/msg | 6.754e+04 | 6.754e+04 | 6.191e+04 | 8.3 % |
| M-04.codec.encode.key | p50 | ns/msg | 215.1 | 214.3 | 218.8 | 2.1 % |
| M-04.codec.encode.lines64k | p50 | ns/msg | 2.421e+05 | 2.429e+05 | 2.196e+05 | 9.6 % |
| M-04.codec.encode.screen50 | p50 | ns/msg | 4.171e+04 | 4.122e+04 | 3.95e+04 | 5.4 % |
| M-04.host.console_share | p95 | ns | 2.433e+05 | 2.304e+05 | 1.968e+05 | 20.2 % |
| M-04.host.input_to_pty_written | p95 | ns | 1.451e+05 | 1.396e+05 | 1.164e+05 | 20.6 % |
| M-04.host.pty_read_to_screen | p95 | ns | 9.94e+04 | 1.019e+05 | 8.91e+04 | 12.9 % |
| M-04.ipc.ping.async | p95 | ns/roundtrip | 2.86e+04 | 2.81e+04 | 2.94e+04 | 4.5 % |
| M-04.ipc.ping.blocking | p95 | ns/roundtrip | 2.47e+04 | 2.54e+04 | 2.62e+04 | 5.9 % |
| M-05.pwsh | p95 | ns | 6.316e+05 | 6.391e+05 | 4.823e+05 | 24.8 % |
| M-07.ipc.connect | p95 | ns/connect | 1.3e+05 | 1.281e+05 | 1.377e+05 | 7.4 % |
| vt.throughput.plain | p50 | MiB/s | 47.33 | 47.35 | 56.5 | 19.4 % |
| vt.throughput.sgr | p50 | MiB/s | 35.22 | 35.13 | 39.62 | 12.7 % |
| vt.throughput.tui | p50 | MiB/s | 79.71 | 78.44 | 88.73 | 12.9 % |

Informational on linux-arm64: M-04.codec.encode.screen50, M-04.host.input_to_pty_written,
M-04.host.console_share, M-04.host.pty_read_to_screen, M-04.ipc.ping.async,
M-04.ipc.ping.blocking, M-05.bash, M-05.pwsh, M-07.ipc.connect. Informational on windows:
M-04.codec.decode.lines64k, M-04.codec.decode.screen50, M-04.codec.encode.lines64k, the three
M-04.host.*, M-05.pwsh, M-07.ipc.connect, the three vt.throughput.*.

## Evidence

* An unchanged second run passes: Windows twice, Linux once (after the table was settled); every
  bench target prints `gate PASSED`.
* `--slow M-04.codec.encode.key=100`: Linux `REGRESSION M-04.codec.encode.key 180.6 -> 340.7
  ns/msg (88.6 %)`, Windows `184.9 -> 300.1 ns/msg (62.3 %)`; no other metric failed in those
  runs. `--slow M-05.bash=2000000` on Linux: the informational metric is reported `INFO (not
  gated)`, 117 % worse, and the gate passes.

## Notes

* Windows machine facts need Windows PowerShell once; on a fresh builder its first start takes
  more than 20 s, so the query timeout is 120 s.
* The farm's job edits `.config/nextest.toml` of its clone; that edit is not counted as a dirty
  tree.
* The M-05 benchmark on Windows copies the pinned ConPTY pair from the image's cache beside its
  binary, as an installation would (optimised builds load only from there, spec §13.2).
* The session-host benchmark on Windows ran with the ConPTY the host selects on that image.
* M0-12's v1 baselines and results are retired (`docs/progress/archive-v1/M0-12-results.md`).

## M-05 end to end (Windows, c7i.2xlarge, optimised build)

Measured on the reference builder in three runs at different commits (pwsh and winps at 5c83bc1, Git Bash at 2e34b6f). **No baseline is stored yet**: `compare_cli::committed_baselines_for_this_platform_are_usable_by_the_gate` requires every committed baseline to come from one commit, so the e2e baselines must be saved together with the others by one `cargo xtask bench --os windows --save-baseline` (my attempt stopped on an expired AWS SSO session). Until then `xtask bench` reports these three as having no baseline. They are listed in `NOT_GATED` (spread unknown).

| Metric | p50 | p95 | Target | n |
|---|---:|---:|---:|---:|
| M-05.e2e.pwsh (PowerShell 7) | 4.72 ms | 5.71 ms | p95 ≤ 15 ms | 3 × 40 |
| M-05.e2e.winps (Windows PowerShell 5.1) | 4.90 ms | 5.79 ms | p95 ≤ 15 ms | 3 × 40 |
| M-05.e2e.gitbash (Git Bash, Prompt level) | 4.30 ms | 5.24 ms | p95 ≤ 15 ms | 3 × 40 |

Machine: Windows Server 2025 (10.0.26100), Intel Xeon Platinum 8375C, 8 logical cores, 16 GiB;
the `bench` profile. The kernel-level `M-05.pwsh` (above, 0.6 ms) is the part inside the shell;
the rest is the client's request, the daemon's store thread and kernel manager, the host hop, and
the delta back.

## M-05 end to end (Linux, c7g.4xlarge, optimised build)

Measured on the reference builder (M3-05: bash, zsh and PowerShell 7 in run 20261123-041757-6287 at 4484b8d, fish in run 20261123-043808-6daf at 1be9e59, `remote run --exclusive
--instance-type c7g.4xlarge --direct-nextest ... -E 'binary(m05e2e)'`, the command `xtask bench
--os linux-arm64` now runs as its second command), with `--save-baseline quiet` so that the
driver stores instead of judging. **No baseline is committed**: as for Windows, the e2e baselines
must come from the same commit as the others, from one `cargo xtask bench --os linux-arm64
--save-baseline`. The shells are the image's: bash 5.2.21, zsh 5.9, fish 3.7.0 (Prompt level,
`prompt.fish`), PowerShell 7.6.9; each started from its detected profile (`first_run::profile_of`)
with the image user's own (empty) configuration.

| Metric | p50 | p95 | Target | n |
|---|---:|---:|---:|---:|
| M-05.e2e.bash | 5.70 ms | 8.01 ms | p95 ≤ 15 ms | 3 × 40 |
| M-05.e2e.zsh | 4.30 ms | 7.33 ms | p95 ≤ 15 ms | 3 × 40 |
| M-05.e2e.pwsh (PowerShell 7) | 4.23 ms | 7.35 ms | p95 ≤ 15 ms | 3 × 40 |
| M-05.e2e.fish (Prompt level) | 4.03 ms | 4.23 ms | p95 ≤ 15 ms | 3 × 40 |

Each row is the repeat the driver selects (the median of three by p95). The three repeats' p95
lay within 7.9–8.7 ms (bash), 7.0–7.5 ms (zsh), 6.7–7.7 ms (PowerShell 7), and 4.2–5.1 ms (fish).

Machine: Ubuntu 24.04, Graviton3 (c7g.4xlarge), 16 vCPUs, 32 GiB; the `bench` profile. The
kernel-level `M-05.bash` (above, about 1.7 ms) is the part inside the shell; fish at Prompt level
has no kernel channel: its run starts when the host has typed the text at a prompt that has been
quiet for 150 ms (`engine_prompt::PROMPT_QUIET`), which the sample's wait for an idle kernel and
250 ms more covers.

Not part of M-05, but what the scenario's own time is made of: a fish run at Prompt level takes
about a second from submit to an idle kernel (debug build, run 20261123-042933-a11e: 73 samples
in 92 s, each started within 5 ms), where bash's takes about 12 ms (its 130 samples took 34 s,
250 ms of each the pause after it). So a Prompt-level shell's
130 samples outlast nextest's default 120 s, and `xtask bench` runs the scenarios in the `ci`
profile (180 s). The scenario prints both medians: for fish on the reference builder 1.013 s to
the run's end and 1.013 s to an idle kernel, the same every time, a timer's worth; why the end of
a fish run comes that late is open (the session host's Prompt-level engine or the daemon; the host
test `fish_runs_at_prompt_level_through_the_host` runs five commands in about a second).

## M-02 and M-03 on an EC2 desktop (indicative)

`integration-tests/tests/scenarios_desktop.rs` (`the_latency_on_a_desktop`, ignored unless
asked for) runs `crates/console-ui/examples/m1_scenarios/latency.ps1` against the real
`console.exe` of an optimised (`bench`) build on a Windows desktop builder (`remote run --desktop`).
Method: the script reads the clock (`QueryPerformanceCounter`), sends one key with `keybd_event`,
and copies a 120 × 40 pixel rectangle of the **composed desktop** (`CopyFromScreen`, so DWM's
composition is included) in a tight loop, until at least half of the pixels the glyph changes
(calibrated by typing the key five times first) differ from the rectangle before the key. The
sample is the time to that copy; its resolution is one copy (about 1-2 ms). Backspace restores
the text between samples. M-02: the glyph `m` typed in the empty input editor; M-03: the same key
at the prompt of Python in a live cell (the echo goes key → session host → daemon → window).
Results (`latency.json`) name the hardware, OS, display and its refresh rate as Windows reports
it, and the build profile. A builder has no GPU: rendering is software, so these numbers are
**indicative** and carry no gate (lead decision 5 of the M1 plan).
First results (run 20261120-085101-7775, `bench` build, EC2 desktop, 100 samples each after 10
untimed): M-02 p50 46.9 ms, p95 62.6 ms, max 77.9 ms; M-03 p50 46.9 ms, p95 62.5 ms, max 91.1 ms.
The two are the same to 0.1 ms with a floor of 46.6 ms and steps of about 16 ms, so the probe is
limited by the basic display adapter's composition (Windows reports 1 Hz) and cannot separate the
editor from a live cell; see `docs/progress/m1-exit.md`. A GPU instance or an in-process
frame-presented timestamp is needed for a real M-02/M-03.