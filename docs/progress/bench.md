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

| `M-05.e2e.{pwsh,winps,gitbash}` (Windows only) | submit to running end to end: `submit_command` → the delta that starts the run, through a real daemon and session host; trivial command, program time excluded; PowerShell 7, Windows PowerShell 5.1, Git Bash (Prompt level), ns |

The end-to-end M-05 is the test target `benchmarks/tests/m05e2e.rs`, not a `cargo bench` target:
session hosts start detached from the daemon's job (spec §6.3), which `cargo bench`'s job object
forbids on Windows. `cargo xtask bench` therefore runs a second remote command on the Windows
reference builder (`remote run --direct-nextest ... --cargo-profile bench --no-capture -E
'binary(m05e2e)'`), whose driver arguments travel in `CONSOLE_BENCH_ARGS` (`;`-separated); its
results and baselines join those of the `cargo bench` command. The test installs the pinned
ConPTY pair beside the programs, as an installation does (optimised builds load it only from
there). Each sample waits for the kernel to be idle and then 250 ms more, because a PowerShell
kernel says "ready" 100 ms after a run ended (`SettleMs` in `kernel.ps1`, which absorbs a late
Ctrl-C): a command submitted within 100 ms of the previous run's end waits for the rest. That
is not part of M-05 (idle kernel), but it is a visible cost of back-to-back commands; with the
settle inside the sample, the p50 was 104 ms and the p95 112 ms.

Not registered yet: M-01, M-06, M-08 (flood), M-09, M-10 (they need the GUI, the daemon, or
long runs). M-02 and M-03 are measured on an EC2 desktop, see below, and not gated.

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

Measured on the reference builder in three runs at different commits (pwsh and winps at d43d05e, Git Bash at 24fcee2). **No baseline is stored yet**: `compare_cli::committed_baselines_for_this_platform_are_usable_by_the_gate` requires every committed baseline to come from one commit, so the e2e baselines must be saved together with the others by one `cargo xtask bench --os windows --save-baseline` (my attempt stopped on an expired AWS SSO session). Until then `xtask bench` reports these three as having no baseline. They are listed in `NOT_GATED` (spread unknown).

| Metric | p50 | p95 | Target | n |
|---|---:|---:|---:|---:|
| M-05.e2e.pwsh (PowerShell 7) | 4.72 ms | 5.71 ms | p95 ≤ 15 ms | 3 × 40 |
| M-05.e2e.winps (Windows PowerShell 5.1) | 4.90 ms | 5.79 ms | p95 ≤ 15 ms | 3 × 40 |
| M-05.e2e.gitbash (Git Bash, Prompt level) | 4.30 ms | 5.24 ms | p95 ≤ 15 ms | 3 × 40 |

Machine: Windows Server 2025 (10.0.26100), Intel Xeon Platinum 8375C, 8 logical cores, 16 GiB;
the `bench` profile. The kernel-level `M-05.pwsh` (above, 0.6 ms) is the part inside the shell;
the rest is the client's request, the daemon's store thread and kernel manager, the host hop, and
the delta back.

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