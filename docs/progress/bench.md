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
