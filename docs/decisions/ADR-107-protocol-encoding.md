# ADR-107: Protocol Buffers over local endpoints with major/minor negotiation; CROP in JSON

Status: Recorded 2026-11-18 (D-07, spec §19.1). Codec validation done on Windows; the numbers are
indicative (see Validation).
Spec: §6.3, §7.1–§7.5, §9.1, §13.5
Evidence: `docs/progress/wp/M0-02.report.md` (and its first version, commit `251b81f`, 2026-11-15);
`crates/console-protocol/benches/codec.rs`; `docs/protocols/client.md`, `docs/protocols/host.md`;
`docs/progress/spikes/H.md` (the hop in a real host)
Replaces: ADR-010 (client–daemon IPC), deleted with this record. Facts of ADR-010 that still
hold are carried below; the ones that do not are listed under Decision.

## Context

Two protocols share one codec and framing: client ↔ daemon (client protocol 2.0) and daemon ↔
session host (host protocol 1.0, a subset of the client messages plus credit-based flow
control). The hot messages are keystrokes, output lines and screen updates; Console's own share
of a keystroke's latency must stay within M-04 (p95 ≤ 1 ms for the daemon and session-host hops,
§1.5).

## Options

1. **JSON everywhere** (rejected in §19.1) and **schemaless binary** (rejected in §19.1).
2. **Protocol Buffers (`prost`) with length-prefixed frames and major/minor negotiation
   (chosen)**; CROP uses JSON because its producers are arbitrary programs and its volume is low
   (§7.2, §9.1).
3. Fallback if the M0 benchmark breaks M-04: hand-encoded hot messages inside a protobuf `bytes`
   field. **Not needed for the measured hot path.**

## Decision

- **Schemas:** packages `console.common.v1`, `console.client.v1`, `console.host.v1` under
  `crates/console-protocol/proto/console/`, compiled in `build.rs` with `protox` 0.10 and
  `prost-build` 0.14, so no system `protoc` is needed on any platform (§13.5). (ADR-010's single
  package `console.v1` remains in the tree for the handshake and error field numbers.)
- **Framing:** 4-byte big-endian payload length, then one protobuf message (`FrameCodec`).
  **Maximum frame 1 MiB** (`MAX_FRAME_LEN`, §7.2; ADR-010's 4 MiB is withdrawn); stream messages
  target 64 KiB (`STREAM_TARGET_LEN`). Every answer and stream message fits one frame; lists are
  paged and every record is bounded (`console_domain::limits`). An oversized frame is rejected
  from its header alone and every framing error is fatal for the connection (ADR-010).
- **Sans I/O:** `console-protocol` does no I/O and has no async runtime dependency; the daemon,
  the GUI and the CLI drive the same codec and handshake functions; transports are in
  `console-platform::ipc` (ADR-010).
- **Handshake:** first frame `hello` (supported versions, one per major with the highest minor;
  client kind `gui`, `cli`, `crop` or `host`; client version; capabilities); the daemon answers
  `hello_ack` (negotiated version, daemon version, channel, **daemon instance ID**: 16 random
  bytes per process) or `error INCOMPATIBLE_VERSION` carrying what it speaks. Same major is
  compatible and minors only add. The result is the highest common major and the lower of the
  two minors. A client lists the current and the previous major; a daemon serves the current and
  the previous host protocol major, so a new daemon reconnects to old hosts (§6.8). A different
  instance ID on reconnect voids every sequence number the client holds. The handshake and error
  messages keep the field numbers of the earlier `console.v1` protocol, so a mismatch with it
  is still reported as `INCOMPATIBLE_VERSION`.
- **Requests:** every request has a non-zero `request_id` and exactly one answer (the named reply
  or `error`); stream events carry `request_id` 0; mutating requests carry a 16-byte
  `operation_id` and apply at most once within 5 minutes, across reconnects (§7.5).
- **Errors** are exactly §7.3's: `STALE_REVISION`, `NOT_FOUND`, `PERMISSION_DENIED`,
  `QUOTA_EXCEEDED`, `UNSUPPORTED`, `INCOMPATIBLE_VERSION`, `BUSY`, `INTERNAL`. ADR-010's
  `INVALID_REQUEST = 7` is withdrawn: a malformed request is answered `UNSUPPORTED`.
- **Evolution rules** (top of `common.proto`): never change or reuse a field number (removed
  fields are `reserved`); new fields, enum values and oneof arms bump the minor; never move an
  existing field into a oneof; receivers ignore unknown fields, and an unknown enum value or
  oneof arm in a message a receiver must act on makes the message invalid. IDs are 16-byte
  UUIDv7; times are milliseconds since the Unix epoch, UTC. `prost` drops unknown fields, so no
  component may read-modify-write a message it relays (ADR-010).
- **Channels:** an endpoint is addressed by release channel only (ADR-010 decision 8); the
  platform layer derives the native name (§7.1).
- **Spec clarifications adopted by default** (STATUS open question 2; the spec is silent):
  malformed requests are answered `UNSUPPORTED` (§7.3 has no "invalid" code); insert, move and
  submit carry no revision (§7.3: "where they edit"; stale edits are cell, view, workspace or
  surface revisions). Line segments and fetch by cell: ADR-106.

## Consequences

- Hot messages stay in protobuf. The fallback stays available inside the same outer schema if a
  later measurement (release builds, real pipes) breaks M-04.
- A paste larger than one frame is sent as ordered `paste` parts; the daemon keeps one paste open
  per kernel session (`docs/protocols/client.md`).
- Contract changes are made only by the lead and bump C-2.x (STATUS).

## Validation

Codec round trip per hop (encode, frame, decode) from `crates/console-protocol/benches/codec.rs`
(`cargo bench -p console-protocol --bench codec`), run by M0-02 on Windows (the development PC)
on 2026-11-15 on a busy machine; the profile is not recorded in the report, and the final report
states "codec benchmark not rerun". **Indicative only.** Client hop / host hop:

| Message | Client ↔ daemon | Daemon ↔ host |
|---|---|---|
| One key event | 0.59 µs | 0.48 µs |
| Live-screen update, 50 changed rows of 200 columns | 103 µs | 100 µs |
| About 64 KiB of output lines | 436 µs | 494 µs |

A keystroke's codec cost on both hops is about 1.1 µs, about 0.1 % of the M-04 budget of 1 ms.
The bulk messages are not keystroke-latency paths; a 64 KiB batch costs about 0.93 ms over its two
hops, and output flow is bounded by credit rather than by this cost. In the real host process
(Spike H, debug builds, EC2) Console's whole share of a typed character, which includes this
codec on both hops, is p95 0.23–0.27 ms (Linux arm64) and 0.23–0.25 ms (Windows) against the 1 ms
limit (`docs/progress/spikes/H.md`).

Tests: `console-protocol` and `console-domain` 257 of 257 (Windows, nextest); the deepest layout
that decodes inside a `views` reply is tested, and 40 nested levels do not decode at all
(`client::apply_layout_request`). Not measured: the codec on Linux; release builds; the 64 KiB
and 256 KiB frame sizes against `STREAM_TARGET_LEN`; M-03's daemon hop with real pipe I/O in the
final daemon. The earlier architecture's review found the Windows bench baselines too noisy to gate on
(`docs/progress/archive-v1/STATUS.md` F-24), so these numbers are not a gate.
