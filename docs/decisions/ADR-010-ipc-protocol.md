# ADR-010: Client↔daemon IPC — protobuf frames, major/minor negotiation

Status: Accepted (2026-11-14) · Spec: §6.5, §6.7, §13.2 · Validation: M0 benchmark (WP M0-08)

## Context

The spec fixes the shape: length-prefixed protobuf (`prost`) over a per-user local endpoint,
with a handshake carrying protocol `major.minor`, client kind, client version, and
capabilities. This ADR records the details the spec leaves open.

## Decision

1. **Schema.** One package `console.v1` in `crates/console-protocol/proto/console/v1/ipc.proto`.
   Compiled in `build.rs` with `protox` 0.10 + `prost-build` 0.14, so no system `protoc` is
   needed on any platform (spec §11.4).
2. **Framing.** 4-byte big-endian payload length, then one message (`ClientFrame` or
   `ServerFrame`). Default payload limit 4 MiB *(tunable)*. An oversized frame is rejected from
   its header alone; every framing error is fatal for the connection.
3. **Sans-I/O.** `console-protocol` performs no I/O and has no async runtime dependency. The
   daemon (Tokio), the GUI (GPUI executor), and the CLI drive the same codec and handshake
   functions. Transports live in `console-platform::ipc`.
4. **Negotiation.** Each side offers one entry per major it speaks with its highest minor for
   that major. The result is the highest common major and the lower of the two minors. The
   daemon serves its own major; clients list the current and the previous major (spec §6.7).
5. **Request/reply.** Clients pick a non-zero `request_id` per request; replies echo it; stream
   events use `request_id = 0`. Mutating requests may carry a 16-byte `operation_id` for
   idempotency (spec §6.5 "Reliability").
6. **Errors.** The six spec codes keep numbers 1–6. Two are added for protocol validation:
   `INVALID_REQUEST = 7` and `INCOMPATIBLE_VERSION = 8`.
7. **Evolution rules** are written at the top of the `.proto` file: never reuse field numbers,
   additive changes bump the minor, never move a field into a `oneof`. `prost` drops unknown
   fields, so no component may read-modify-write a message it relays.
8. **Channels.** An endpoint is addressed by release channel only (`stable`, `preview`, `dev`,
   or a validated custom name for tests). The platform layer derives the native name.

## Rejected

- JSON everywhere / schemaless binary (spec §18).
- `tokio_util::codec` traits in the protocol crate: would tie the GUI to Tokio types.

## Consequences

- If the M0 benchmark shows protobuf decoding breaks the M-03 budget (≤ 1 ms p95 daemon hop),
  hot delta messages move into a hand-rolled encoding inside a `bytes` field, without changing
  the outer schema (spec §6.5).
