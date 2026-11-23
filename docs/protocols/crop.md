# CROP endpoint protocol

What a producer (a program of a kernel session that attaches typed results, such as
`console show`) and its session's CROP endpoint say to each other (spec §9.1, §9.2, §9.5, §12.1;
ADR-115). The reference implementation is `console-crop` (`wire`, `message`, `producer`). The
endpoint is the session host's (`apps/console-host/src/crop.rs`); inside a WSL2 distribution it
is the agent's socket, which checks the token line itself and relays the rest of the connection
to the session host unchanged. What the host relays to the daemon is in `host.md` "Rich output
(1.3)"; what clients read is in `client.md` "Typed output items and assets".

## The endpoint and the token

A kernel's environment holds `CONSOLE_CROP_ENDPOINT`, the endpoint's native name (a named pipe
`\\.\pipe\…` on Windows, an absolute Unix socket path elsewhere), and `CONSOLE_CROP_TOKEN`, 64
hex digits, fresh for each kernel session and worthless once it ends. Without both, a producer
prints its fallback text instead. Only processes of the same user can connect (spec §7.1).

## Token line

A connection begins with the token and a line feed, at most 129 bytes in all, sent within 2 s.
The endpoint compares the token in constant time. A wrong token, or none in time, closes the
connection without an answer. Refusals are rate-limited: after a burst of 4, one a second, with a
pause of at most 1 s, during which the refused connection's place stays taken.

## Frames

After the token line, both directions carry frames: a kind byte, the payload's length as four
little-endian bytes, then the payload.

| Kind | Byte | Payload |
|---|---|---|
| JSON | `J` | one JSON message of at most 1,000,000 bytes; each answer is one, of at most 4 KiB |
| Data | `D` | 1 byte to 768 KiB of the asset being uploaded |

## Requests

After the first answer, in any order and any number of times:

- **An asset**: `{"crop": 1, "asset": {"name": "chart", "media_type": "image/png", "size": 12345}}`,
  then data frames that add up to `size` exactly (1 byte to 100,000,000). The name is 1 to 64
  bytes of ASCII letters, digits, `.`, `_`, and `-`, used once on its connection.
- **An item**: `{"crop": 1, "kind": "console.table", "schema_version": 1, "fallback_text":
  "...", "payload": {...}, "assets": ["chart"]}`. `fallback_text` is required. `assets` names at
  most 16 assets uploaded before it on the same connection; the payload refers to them by their
  place in that list.

The kinds of schema version 1 and their payloads:

| Kind | Payload |
|---|---|
| `console.table` | `{"columns": [{"name": "...", "type": "string" \| "number" \| "boolean"}], "rows": [[...]]}`: 1 to 1,024 columns, one cell per column, each `null` or a value of its column's type; the canonical payload writes a number in the shorter of its plain and exponent form (`1e15`, `12`), at most one byte longer than the producer wrote it (a number written as `11e3` becomes `11000`) |
| `console.image` | `{"asset": 0, "width": 640, "height": 480, "alt": "..."}`: exactly one asset, PNG, JPEG, GIF, or WebP, at most 50 megapixels; size and text optional |
| `console.markdown` | `{"markdown": "..."}`; without it, the fallback text is the Markdown |
| `console.text` | `{"text": "..."}`; without it, the fallback text is the text |

## Answers

| Answer | When |
|---|---|
| `{"status": "ok"}` | The token was accepted, as the first answer; submissions may follow |
| `{"status": "ok", "asset": "<name>"}` | The asset's last part was taken |
| `{"status": "ok", "item": "<UUID>"}` | The item was taken; with `"error": "<reason>"` when it became an error item |
| `{"status": "unavailable"}` | The session takes no rich output now (its daemon is earlier than host protocol 1.3, or the session ended): nothing was kept, and the producer shows its fallback text |
| `{"status": "busy"}` | No room for another connection now, instead of the first answer, possibly before the token line was read: the connection ends, and the producer may try later or show its fallback text |
| `{"status": "failed", "reason": "..."}` | A rule of this protocol was broken (a data frame outside an asset or beyond its size, a message inside an asset, a repeated asset name, too many assets, an unknown frame kind): the connection ends |

## Limits

All *tunable*:

- At most 8 connections presenting their token, and at most 16 whose token was accepted (the
  endpoint's own and those a WSL2 agent relays, together), per session. A further one is answered
  busy.
- A connection that sends nothing for 10 s after its token line is closed.
- At most 256 assets per connection.
- A JSON message over 1,000,000 bytes is read only that far. It becomes an error item with
  whatever fallback text that part holds, and the connection is closed.
- When the session host's budget of 8 MB of messages not yet stored is full, the endpoint stops
  reading, and producers block until the daemon has stored what came before.

## Error items

The endpoint never refuses an item for its content. An unknown kind or schema version, a
payload that does not match its kind, a message that is not valid JSON or is over 1 MB, or an
item naming an asset not uploaded on its connection becomes an **error item**. An error item
keeps the producer's fallback text (control characters but tab and line feed removed, at most
1 MB) and its kind when that is valid (otherwise `console.error`), and has no payload and no
assets. The answer's `error` gives the reason, which never contains the item's content.

The daemon checks every item again and can still make one an error item after the endpoint
answered: when an asset it names did not fit a quota, came while 16 others of the session were
unfinished, or stopped arriving for 60 s, or when its own content does not fit its document's
quota. The answer does not say so; clients see the item's state (`client.md` "Typed output items
and assets").
