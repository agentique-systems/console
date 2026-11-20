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

Not registered yet: M-01, M-02, M-03, M-06, M-09, M-10 (they need the GUI, the daemon, or long
runs). M-08 runs on its own; see "M-08: the output flood" below.

## M-08: the output flood

`cargo xtask bench --os windows --metric M-08 [--save-baseline]` runs
`benchmarks/tests/flood.rs` (feature `flood`) on the reference builder: `remote run --exclusive
--instance-type <reference> --direct-nextest --prepare "build --profile bench -p consoled -p
console-host" -- nextest run --cargo-profile bench --profile ci -p console-benchmarks --features
console-benchmarks/flood --test flood`. It cannot be a `cargo bench` target: the daemon starts
session hosts detached, which cargo's job forbids on Windows. It runs alone (`--metric M-08`
only, no `--slow`), writes its results like the bench targets, always offers them as baseline
candidates (collected with `--save-baseline`), and judges them when baselines of M-08 exist.

| Id | What |
|---|---|
| `M-08.flood.ingest` | 1 GB of 80-byte lines (79 ASCII characters and a newline) from a Raw kernel through the real daemon, session host, and pseudoterminal: kernel bytes per second from the run's first growth to its end in the client's document deltas, per quarter of the flood, MB/s; the daemon publishes a size delta when it plans the commit, at most one commit before it is durable, which over 1 GB leaves the rate unchanged |
| `M-08.flood.live_cell` | meanwhile, key event sent by a client into another surface's live cell → the screen update with its echo at the client, ns (p95); no GUI |
| `M-08.idle.live_cell` | the same with nothing else running: the reference of the "× 2" rule |
| `M-08.stage.pty` | the kernel through the pseudoterminal alone (pinned ConPTY on Windows), read and thrown away, MB/s |
| `M-08.stage.host` | the kernel through a `console-host` binary to a stand-in daemon that acknowledges at once (pseudoterminal, scanner, emulator, line conversion, framing), MB/s |
| `M-08.stage.store` | the store's work for the same lines: writer, chunk files, a transaction with the size delta, budget check, and acknowledged sequence every 256 KB (spec §10.2), a 64 MB surface budget so that output is removed as it goes, MB/s |

The test also fails on the functional parts of Scenario H and §10.3: the flood finishes within
90 s with every line, its last lines are fetched back, its oldest lines were removed while it ran
(surface budget 500 MB), its surface holds at most 500 MB of chunk files afterwards, and the
daemon's working set grows by less than 128 MiB. It prints `TARGET met / NOT met` for ≥ 50 MB/s
and for the live cell's p95 within twice its idle p95; those are reported, not gated.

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

Fixes before run 2 (all in `9e9f910`): input waits only behind commands and input of its own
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

Baselines: `benchmarks/baselines/windows/M-08.*.json` are run 3's (state `quiet`); the six
metrics are informational until three runs give their spread (`NOT_GATED`).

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
