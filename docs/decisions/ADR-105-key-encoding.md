# ADR-105: Key events are encoded into bytes by the session host, using the terminal's current modes

Status: Recorded 2026-11-18 (D-05, spec §19.1). Validation by kernel and compatibility tests is
**pending M1**: the key encoder does not exist yet.
Spec: §3.3, §4.6, §5.5, §8.3, §8.4, §12.2, §15.2
Evidence: `docs/progress/spikes/E1.md` §5 (what the pinned ConPTY delivers for each encoding);
`docs/progress/spikes/H.md` (the host's current input handling)

## Context

Which bytes a key produces depends on modes the program set at the moment (application cursor
keys, keypad mode, kitty keyboard flags, mouse encoding, bracketed paste, and on Windows
ConPTY's win32-input-mode). Only the session host sees those modes when input is written. A
client that encoded bytes would need copies of the modes, and they can change between the key
press and its arrival.

## Options

1. **Clients encode bytes against copied modes** (rejected in §19.1).
2. **The session host encodes (chosen).** Clients send key events with full information: key,
   text produced, modifiers with side, AltGr state, repeat, physical key where the platform
   provides it, and never encode bytes (§5.5).

## Decision

Key encoding happens in the session host (§5.5): legacy encoding, application cursor and keypad
modes, modifyOtherKeys, the kitty keyboard protocol (P1), mouse encodings (X10, 1000/1002/1003,
SGR 1006), focus events (1004), bracketed paste (2004), and win32-input-mode where the console
host requests it. The encoder lives in `console-terminal` (§14.1) and is called by the engine in
`console-session`.

Rules taken from Spike E part 1 for native Windows sessions (E1.md "Proposed decision" item 5;
pinned ConPTY 1.25.261109001 on Windows 10 22H2):

- Send **win32-input-mode** key events whenever the console host asked for them. The pinned host
  asks exactly once, at creation (`CSI ? 9001 h`, with focus reports `CSI ? 1004 h`), and turns
  both off at close. Plain VT loses Ctrl+Space (arrives as Ctrl plus VK 0x40, or nothing for a
  VT-input reader), AltGr (the key of the host's layout, no Left-Ctrl event), and keys not on the
  host's layout (VK 0 and scan code 0) for console-API programs; win32-input-mode delivers them
  exactly. For VT-input programs the host encodes per the program's own modes: Up after DECCKM
  arrives as `ESC O A`.
- Send **plain bytes** for bracketed paste (the pinned host passes it through to VT-input
  programs unchanged; it strips the markers for console-API readers and delivers LF as
  Ctrl+Enter) and for **kitty-encoded keys** once a program has pushed kitty flags (passed
  through exactly to VT-input programs; garbage, one key-down per byte, in plain VT for
  console-API readers).
- Without the request (in-box ConPTY), send plain VT encoded per the emulator's modes. The
  in-box host drops win32-input-mode input silently and produces nothing for kitty keys or focus.

Paste is sanitized as one text and wrapped in one bracketed-paste start and end around the whole
paste, with newlines sent as CR (§4.6, §12.2; `docs/protocols/client.md` "Paste").

## Consequences

- The host protocol's `input` carries events, never bytes; it is numbered per kernel session and
  dropped if its run is no longer running or the number is not above the last applied
  (`docs/protocols/host.md`).
- **State today (Spike H):** the engine writes text and pastes (sanitized, CR line ends across
  parts, bracketed when mode 2004 is on) and writes a key only as its text, and only without
  Ctrl, Alt or Super. The encoder moves into `console-terminal` in M1.
- A non-BMP character typed into a raw-mode `ReadFile` reader through the pinned ConPTY arrives
  as two U+FFFD (a surrogate pair is converted unit by unit); line mode and console-API readers
  are exact. This is a native Windows fidelity limitation to list in §13.6 (E1.md item 6).

## Validation

What M0 measured is the platform behaviour above (E1.md §5, Windows 10 22H2, this PC, pinned
and in-box ConPTY, 2026-11-15; the key table of the suite's `input-keys` record, for the three
input paths), and the cost of the host's input hop: input sent to bytes written, in-process,
p50 0.081 ms, p95 0.108 ms (Windows EC2, in-box ConPTY) and p50 0.075 ms, p95 0.091 ms (Linux
arm64), debug builds (H.md).

**M1 (WP M1-03, 2026-11-19): the encoder exists and is proven by tests on Windows EC2 (Windows
Server 2025, pinned ConPTY 1.25.261109001) and Linux arm64 EC2 (Ubuntu 24.04).** It is
`console_terminal::input`, called by `console-session`'s `InputEncoder` with
`Emulator::modes()` at the moment of encoding; the emulator adapter follows modifyOtherKeys
and win32-input-mode itself (the library keeps neither).

- *Encoder* (`crates/console-terminal/tests/encode`, both OSes): the v1 suite ported to the
  contract's events (legacy, application cursor and keypad, modifyOtherKeys levels 1 and 2,
  kitty flags 1–16, X10/1000/1002/1003 with X10, UTF-8 and SGR coordinates, focus, alternate
  scroll, paste across parts) plus win32-input-mode records derived from the event, with
  property tests (2,000 cases each).
- *Engine* (`console-session/src/input.rs`): input through `Engine` and the daemon's `Link` is
  written encoded with the modes of the output fed before it; ConPTY's start-up sequence fed
  to the emulator turns on records and focus reports and gets its DA1 answered.
- *Real programs* (`console-pty/tests/contract/keys.rs`): every E1 `input-keys` key (Ctrl+Space,
  AltGr+q, `é` from a French layout, Ctrl+C as a key, arrows, F-keys, Alt and Ctrl
  combinations) reaches a console-API reader as exactly the records sent, and a VT-input reader
  as the VT bytes of E1; focus reports arrive as focus records; Up after the program set DECCKM
  arrives as `ESC O A`; after a kitty push, `CSI 97;5u`, `CSI 27u`, `CSI 13;2u` arrive exactly.
  On Linux a raw-mode reader gets exactly the encoded bytes, also in the program's DECCKM,
  modifyOtherKeys 2, focus, and bracketed-paste modes.
- *Found and fixed by these tests:* the pinned console host recognizes AltGr only from AltGr's
  own key events. With left Control and right Alt only in the key's state, a VT-input reader
  got NUL for AltGr+q; wrapped in the left-Control and right-Alt records (as Windows and E1
  send them) it gets `@`. Shift, Control, and Alt need no records of their own.

Not covered: Windows 10 22H2 and Windows 11 (EC2 runs Server 2025), the in-box ConPTY (not
re-measured; E1 stands), ARM64 Windows, macOS; mouse input to console-API readers through
ConPTY; programs that request kitty report-all-keys; real TUIs (nvim, Python REPL: scenarios
D and E). The session host does not yet hand ConPTY's start-up sequence to the emulator (it
drops it, WP M1-02): until it does, a native Windows session sends plain VT.
