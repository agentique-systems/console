# WP M0-12: local endpoint and frame-size measurements (Windows)

Tables for `docs/progress/wp/M0-12.report.md`. Generated from the result files of three runs of
`--bench ipc_roundtrip` and three runs of `--bench codec_p95`.

**These numbers are indicative only.** The machine was in use by a person and by other build
workers during every run (total CPU load 14-62 % when each suite started). Nothing here is a
pass or a fail of M-03 or M-05.

## Conditions

- Commands: `pwsh scripts/cargo-slot.ps1 bench -p console-benchmarks --bench ipc_roundtrip -- --out <dir>`
  (measured before run IDs existed; give both suites one `--run-id` now)
  and the same with `--bench codec_p95`; no `--release` flag (`cargo bench` builds the optimised
  bench profile). Suite time: 31-34 s (`ipc_roundtrip`), 73-80 s (`codec_p95`); time box 300 s.
- Each run repeats every measurement three times; a table cell is the repeat of that run with
  the median gate statistic. "run 1 / 2 / 3" are the three separate runs.
- Batches are fixed in code (`codec::FIXED_BATCHES`, `ipc::STREAM_PLANS`) and stored in every
  result; `batch` is the number of operations timed per sample.
- MB = 10^6 bytes of frames (4-byte header included).

## What the endpoint numbers include

One process plays both sides: a stand-in daemon (Tokio multi-thread runtime, 2 workers, the
product's `Listener`, `FrameReader`, `FrameWriter`) and a client on the main thread (the
product's `blocking` client, or its Tokio client where the metric says `async`). Every number
includes encoding and decoding with `FrameCodec`, the system calls of both sides, and the
peer's wake-up through the named pipe. The connect metric also includes both identity checks,
the handle clone for the writer, version negotiation, and the creation of the next pipe instance.

**Not included:** a PTY, VT parsing, the block model, rendering, a second process, the hand-off
from a reader thread to the UI thread, and any daemon work between request and reply. The
budget columns therefore compare a transport time with a budget; they do not measure the
metric.

- `ping`: `PingRequest` -> `PingResponse`. Frames are 10-14 bytes on the wire (the recorded
  `request_bytes`/`reply_bytes` of 10 are for the smallest IDs).
- `echo`: the keypress-echo shape. A 31-byte `SessionInputRequest` (1 byte of input) is
  answered with a 224-byte one-row `DocumentDelta` stream frame; client send -> client receive.
- `connect`: `blocking::connect` + `Hello` -> `HelloAck` on a new connection, 1,000 per repeat.
- `stream`: one `DocumentSubscribeRequest`, then 256 MiB of `DocumentDelta` frames per repeat,
  server -> client; the interval is the time between two decoded frames at the client while
  the server sends as fast as the client reads.

## Results

Machine: Microsoft Windows 10 Home (10.0.19045.6466), AMD Ryzen 5 5600X 6-Core Processor, 12 logical cores, 15.9 GiB RAM; rustc 1.97.1 (8bab26f4f 2026-07-14); profile release (opt-level 3, codegen-units 32); Defender real-time True; display 165 Hz; priority Normal.
Measured commit: eb4c91e425, clean working tree. Total CPU load sampled before each of the two suites: run 1: 14 and 23 %, run 2: 21 and 62 %, run 3: 32 and 59 %.

### Endpoint round trips (single samples; 100,000 per repeat, connect 1,000 per repeat)

| Metric | batch | reply or frame B | p50 run 1 / 2 / 3 (us) | p95 run 1 / 2 / 3 (us) | p99 run 1 / 2 / 3 (us) | p95 as % of budget, run 1 / 2 / 3 |
|---|---:|---:|---|---|---|---|
| `M-03.ipc.ping.blocking` | 1 | 10 | 13.80 / 12.30 / 12.70 | 24.00 / 18.30 / 20.80 | 33.30 / 24.90 / 27.50 | 2.4 / 1.83 / 2.08 % of M-03 |
| `M-03.ipc.ping.async` | 1 | 10 | 14.10 / 13.40 / 13.80 | 26.60 / 20.40 / 21.30 | 39.40 / 27.40 / 27.10 | 2.66 / 2.04 / 2.13 % of M-03 |
| `M-03.ipc.echo.blocking` | 1 | 224 | 18.00 / 14.40 / 16.00 | 32.10 / 28.20 / 30.70 | 47.20 / 39.40 / 39.90 | 3.21 / 2.82 / 3.07 % of M-03 |
| `M-05.ipc.connect.blocking` | 1 | - | 77.10 / 120.6 / 107.3 | 107.8 / 304.3 / 148.4 | 179.8 / 637.7 / 223.3 | 0.0359 / 0.101 / 0.0495 % of M-05 |

### Stream, server -> client: interval between decoded frames

| Metric | batch | reply or frame B | p50 run 1 / 2 / 3 (us) | p95 run 1 / 2 / 3 (us) | p99 run 1 / 2 / 3 (us) | p95 as % of budget, run 1 / 2 / 3 |
|---|---:|---:|---|---|---|---|
| `ipc.stream.16kib.frame` | 1 | 16356 | 47.50 / 51.90 / 62.30 | 92.40 / 107.8 / 115.8 | 118.8 / 168.4 / 167.5 | 9.24 / 10.8 / 11.6 % of M-03 |
| `ipc.stream.64kib.frame` | 1 | 65425 | 255.3 / 228.8 / 261.1 | 412.2 / 370.7 / 421.5 | 483.7 / 447.4 / 489.4 | 41.2 / 37.1 / 42.1 % of M-03 |
| `ipc.stream.64kib.async.frame` | 1 | 65425 | 242.3 / 225.7 / 238.5 | 389.3 / 370.5 / 374.9 | 441.6 / 433.0 / 414.1 | 38.9 / 37 / 37.5 % of M-03 |
| `ipc.stream.256kib.frame` | 1 | 261984 | 991.6 / 927.5 / 1164 | 1703 / 1297 / 1709 | 1783 / 1544 / 2089 | 170 / 130 / 171 % of M-03 |
| `ipc.stream.1mib.frame` | 1 | 1048548 | 4504 / 4440 / 5278 | 7185 / 7072 / 6906 | 9450 / 10240 / 9966 | 719 / 707 / 691 % of M-03 |

### Stream, server -> client: throughput (1 MiB of frames per sample, 256 samples per repeat)

| Metric | batch (frames) | frame B | p50 run 1 / 2 / 3 (MB/s) | min run 1 / 2 / 3 (MB/s) |
|---|---:|---:|---|---|
| `ipc.stream.16kib.throughput` | 64 | 16356 | 287 / 284 / 243 | 194 / 50 / 153 |
| `ipc.stream.64kib.throughput` | 16 | 65425 | 237 / 272 / 237 | 124 / 157 / 140 |
| `ipc.stream.64kib.async.throughput` | 16 | 65425 | 248 / 280 / 258 | 156 / 174 / 174 |
| `ipc.stream.256kib.throughput` | 4 | 261984 | 253 / 279 / 222 | 150 / 137 / 127 |
| `ipc.stream.1mib.throughput` | 1 | 1048548 | 232 / 236 / 199 | 65 / 101 / 104 |

### Frame-size sweep, codec only (one frame per sample, 2,000 samples per repeat)

| Metric | batch | reply or frame B | p50 run 1 / 2 / 3 (us) | p95 run 1 / 2 / 3 (us) | p99 run 1 / 2 / 3 (us) | p95 as % of budget, run 1 / 2 / 3 |
|---|---:|---:|---|---|---|---|
| `M-03.codec.encode.16kib` | 1 | 16356 | 20.40 / 20.40 / 20.60 | 39.30 / 36.80 / 36.50 | 43.90 / 39.50 / 43.10 | 3.93 / 3.68 / 3.65 % of M-03 |
| `M-03.codec.decode.16kib` | 1 | 16356 | 42.40 / 41.50 / 56.20 | 80.20 / 75.40 / 86.50 | 84.90 / 83.30 / 163.3 | 8.02 / 7.54 / 8.65 % of M-03 |
| `M-03.codec.encode.64kib` | 1 | 65425 | 89.10 / 87.20 / 89.60 | 164.1 / 172.3 / 157.5 | 195.7 / 207.3 / 185.1 | 16.4 / 17.2 / 15.8 % of M-03 |
| `M-03.codec.decode.64kib` | 1 | 65425 | 248.6 / 225.1 / 223.0 | 396.2 / 356.4 / 359.9 | 436.2 / 401.4 / 410.9 | 39.6 / 35.6 / 36 % of M-03 |
| `M-03.codec.encode.256kib` | 1 | 261984 | 612.2 / 547.6 / 536.6 | 882.7 / 746.9 / 741.7 | 957.6 / 841.1 / 861.8 | 88.3 / 74.7 / 74.2 % of M-03 |
| `M-03.codec.decode.256kib` | 1 | 261984 | 982.4 / 1003 / 978.0 | 1652 / 1384 / 1352 | 1999 / 1493 / 1533 | 165 / 138 / 135 % of M-03 |
| `M-03.codec.encode.1mib` | 1 | 1048548 | 3180 / 3210 / 3044 | 4346 / 4129 / 3701 | 5363 / 5339 / 4129 | 435 / 413 / 370 % of M-03 |
| `M-03.codec.decode.1mib` | 1 | 1048548 | 4982 / 4310 / 4483 | 7735 / 5342 / 6431 | 10377 / 6197 / 7550 | 774 / 534 / 643 % of M-03 |

### Codec, small messages (batch means; headline: single samples)

| Metric | batch | reply or frame B | p50 run 1 / 2 / 3 (us) | p95 run 1 / 2 / 3 (us) | p99 run 1 / 2 / 3 (us) | p95 as % of budget, run 1 / 2 / 3 |
|---|---:|---:|---|---|---|---|
| `M-03.codec.decode.1row` | 64 | 224 | 0.608 / 0.602 / 0.606 | 1.198 / 1.108 / 1.273 | 1.413 / 1.316 / 1.350 | 0.12 / 0.111 / 0.127 % of M-03 |
| `M-03.codec.decode.200rows` | 1 | 40917 | 134.0 / 126.4 / 155.3 | 227.3 / 213.2 / 236.2 | 254.5 / 231.5 / 276.4 | 22.7 / 21.3 / 23.6 % of M-03 |
| `M-03.codec.decode.24rows` | 4 | 5164 | 12.93 / 12.75 / 15.40 | 24.65 / 24.30 / 28.52 | 25.95 / 26.70 / 57.90 | 2.46 / 2.43 / 2.85 % of M-03 |
| `M-03.codec.decode.input` | 256 | 31 | 0.207 / 0.194 / 0.198 | 0.399 / 0.342 / 0.401 | 0.419 / 0.370 / 0.607 | 0.0399 / 0.0342 / 0.0401 % of M-03 |
| `M-03.codec.decode.toy` | 256 | 35 | 0.161 / 0.152 / 0.152 | 0.299 / 0.261 / 0.260 | 0.540 / 0.278 / 0.277 | 0.0299 / 0.0261 / 0.026 % of M-03 |
| `M-03.codec.encode.1row` | 256 | 224 | 0.224 / 0.214 / 0.268 | 0.430 / 0.368 / 0.439 | 0.450 / 0.409 / 0.797 | 0.043 / 0.0368 / 0.0439 % of M-03 |
| `M-03.codec.encode.200rows` | 1 | 40917 | 55.80 / 53.20 / 78.20 | 104.2 / 97.80 / 139.5 | 118.4 / 124.0 / 286.6 | 10.4 / 9.78 / 14 % of M-03 |
| `M-03.codec.encode.24rows` | 8 | 5164 | 6.463 / 6.312 / 6.362 | 10.76 / 10.32 / 11.43 | 12.70 / 11.84 / 12.68 | 1.08 / 1.03 / 1.14 % of M-03 |
| `M-03.codec.encode.input` | 1024 | 31 | 0.050 / 0.050 / 0.049 | 0.090 / 0.085 / 0.081 | 0.100 / 0.098 / 0.089 | 0.00901 / 0.00853 / 0.00809 % of M-03 |
| `M-03.codec.encode.toy` | 1024 | 35 | 0.057 / 0.049 / 0.049 | 0.100 / 0.084 / 0.077 | 0.125 / 0.092 / 0.084 | 0.01 / 0.00837 / 0.00769 % of M-03 |
| `M-03.codec.roundtrip.24rows` | 1 | 5164 | 19.60 / 19.70 / 19.20 | 38.40 / 37.80 / 34.80 | 43.80 / 51.90 / 38.10 | 3.84 / 3.78 / 3.48 % of M-03 |

### Codec decode throughput

| Metric | batch (frames) | frame B | p50 run 1 / 2 / 3 (MB/s) | min run 1 / 2 / 3 (MB/s) |
|---|---:|---:|---|---|
| `M-03.codec.decode.1mib.throughput` | 1 | 1048548 | 210 / 243 / 234 | 66 / 129 / 109 |

### Sweep summary (median of the three runs)

| Frame size | frame B | codec encode + decode p50 / p95 (us) | interval between decoded frames p50 / p95 (us) | interval p95 against 1 ms | throughput p50 (MB/s) | codec ns per KiB (p50) |
|---|---:|---|---|---:|---:|---:|
| 16kib | 16356 | 62.80 / 119.5 | 51.90 / 107.8 | 10.8 % | 284 | 3932 |
| 64kib | 65425 | 312.6 / 528.7 | 255.3 / 412.2 | 41.2 % | 237 | 4893 |
| 256kib | 261984 | 1551 / 2131 | 991.6 / 1703 | 170.3 % | 253 | 6061 |
| 1mib | 1048548 | 7527 / 10133 | 4504 / 7072 | 707.2 % | 232 | 7351 |


## Reading the numbers

M-03 is defined on daemon-side timestamps (input received -> delta sent, spec 2.4). Nothing
below is such a timestamp, so every "% of the M-03 budget" is a yardstick: it says how a
measured time compares with 1 ms, not how much of the daemon hop it is.

1. **Round trip.** A small request/reply costs 12.3-14.1 us at p50 and 18.3-26.6 us at p95:
   1.8-2.7 % of 1 ms. The blocking and the Tokio client do not differ beyond run-to-run spread.
2. **Keypress echo shape.** p50 14.4-18.0 us, p95 28.2-32.1 us: 2.8-3.2 % of 1 ms.
3. **Connect + handshake.** p50 77-121 us, p95 108-304 us: 0.04-0.10 % of the 300 ms M-05
   budget. Run 2 is an outlier at p95 (304 us against 108 and 148 us); the slowest of the
   9,000 timed connections took 5.1 ms.
4. **Stream throughput.** 237-272 MB/s at 64 KiB frames (blocking client), 248-280 MB/s with
   the Tokio client.
5. **What the stream interval is.** The `ipc.stream.*.frame` metric is the interval between two
   decoded frames at the client while the server sends as fast as the client reads (a saturated
   stream). It is not the time a frame occupies the connection, and it is not the delay of an
   input echo queued behind a frame: neither was measured.
6. **Inference, not a measurement:** the interval (p50 229-261 us at 64 KiB) is close to the
   client's decode time for one frame in the separate codec suite (p50 223-249 us). That
   suggests the stream is bound by protobuf decoding on the client thread, not by the pipe.
   The two numbers come from two suites and different runs; no experiment here varies decode
   cost alone.
7. **Frame size.** Throughput does not improve with larger frames (16 KiB 243-287, 64 KiB
   237-272, 256 KiB 222-279, 1 MiB 199-236 MB/s). Both per-frame figures grow in proportion to
   the frame size, and codec cost per KiB rises from 3.9 us (16 KiB) to 7.4 us (1 MiB).

## Recommended stream-frame target: keep 64 KiB

The measurements support `console_protocol::STREAM_FRAME_TARGET_LEN` = 64 KiB as an upper
bound. Two per-frame figures, both yardsticks against the 1 ms of M-03, p95 of runs 1 / 2 / 3:

| Frame size | interval between decoded frames (saturated stream) | codec encode + decode of one frame |
|---|---|---|
| 16 KiB | 92 / 108 / 116 us = 9-12 % | 120 / 112 / 123 us = 11-12 % |
| 64 KiB | 412 / 371 / 422 us = 37-42 % | 560 / 529 / 517 us = 52-56 % (about 53 %) |
| 256 KiB | 1703 / 1297 / 1709 us = 130-171 % | 2535 / 2131 / 2094 us = 209-254 % |

- At 64 KiB both figures stay below 1 ms with room to spare, on a shared machine.
- At 256 KiB both exceed 1 ms, also at p50 (interval 0.93-1.16 ms; encode + decode 1.5-1.6 ms).
- A 200-row delta is 40,917 bytes, so one full-screen update fits in one 64 KiB frame.
- 16 KiB costs no throughput and is about four times cheaper per frame, but splits a 200-row
  update into three frames. It is the fallback if the daemon-side M-03 measurement shows too
  little margin at 64 KiB.

## Baselines and the gate

- The 34 files in `benchmarks/baselines/windows/` are **run 2**, stored with
  `bench-compare --save-baseline --conditions shared` (run 2 was chosen before the results were
  read). They are marked `shared`: the gate refuses them unless `--allow-shared-baseline` is
  given.
- `bench-compare --current <run 1>`: exit 1, 34 of 34 `INCOMPARABLE` (shared baseline).
- With `--allow-shared-baseline`, unchanged code does **not** pass against them: run 1 has 12 of
  34 metrics more than 10 % worse (largest: `ipc.stream.256kib.frame` p95 +31.2 %), run 3 has
  12 of 34 (largest: `M-03.codec.encode.200rows` p50 +47.0 %). The batches were identical in
  all three runs, so calibration is not the cause; the load on the machine is the most likely
  one. The gate must not be wired into CI before baselines exist that were taken on a quiet
  machine.
- After the review fix round the baselines were **not** re-taken (the file format did not
  force it). They carry no run ID, which a baseline does not need. Results written by the
  current code record `timer_step_ns` for the IPC metrics and a reworded `budget` condition for
  the five `ipc.stream.*.frame` metrics, so a comparison against these baselines prints a
  `note:` for those conditions until the baselines are stored again.

## Not measured

M-03 itself (daemon-side timestamps, input received -> delta sent, with a PTY and the VT
parser); the delay of an input echo queued behind a stream frame; M-05 itself (connect -> first
usable frame, including subscribe and snapshot); M-01, M-02, M-04, M-06, M-07, M-08; two
separate processes; Linux and macOS (the Unix code paths are compile-checked only).
