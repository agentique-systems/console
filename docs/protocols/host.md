# Host protocol (daemon ↔ session host)

Spec §6.3. Authoritative schema: `crates/console-protocol/proto/console/host/v1/host.proto`,
with the shared messages in `proto/console/common/v1/common.proto`. Rust side:
`console_protocol::host`. Contract version C-2.3, protocol version **1.3**: 1.0 plus, in 1.1,
`complete` / `completions`, the discarded type-ahead in `run_started`, and the fallback to Raw
level (a fallback run in `launch`, `kernel_hello` RAW), in 1.2 the modifier and media keys
and a key event's shifted character and Windows virtual key in `input` (see "Keys (1.2)") and
OSC 52 clipboard writes (see "Clipboard (1.2)"), and in 1.3 CROP items and assets (see "Rich
output (1.3)"), path and link questions (see "Paths and links (1.3)"), a WSL2 kernel's user
and shell, or its fallback mode and why, in `kernel_hello` (see "WSL2 identity and fallback
(1.3)"), and `kernel_lost` (see "A lost kernel (1.3)"). A daemon of this build serves 1.0, 1.1,
and 1.2 hosts (negotiation takes the lower minor; 1.3 once it takes items, see "Versions"), asks
only hosts of 1.1 or later to complete (`host::supports_completion`), names a fallback run only
to them, and sends the keys of 1.2 and `clipboard_decision` only to hosts of 1.2
(`host::supports_input`, `host::supports_clipboard`).

It is a subset of the client protocol's messages (the shared `console.common.v1` package:
launch specs, input events, output lines, screen updates, kernel exits) plus credit-based
flow control in both directions. Same framing and frame limit (1 MiB) as the client protocol.

## Connection

1. The session host exposes one private endpoint (spec §6.3) and registers it in the runtime
   directory. The daemon connects: when it started the host, and again after a daemon restart
   or upgrade (spec §6.8, §10.4).
2. The host sends `hello` (client kind `host`); the daemon answers `hello_ack` (version,
   channel, daemon instance ID) or `error`. A daemon serves the current and the previous host
   protocol major, so a new daemon reconnects to old hosts.

   The host serves one daemon connection at a time, and a new connection becomes it only when
   its answer is a `hello_ack` of a version the host speaks from a daemon of the host's own
   release channel. Until then the connected daemon keeps the session: a connection that
   closes without answering (a probe that looks whether the host listens), never answers, names
   another channel, or answers with anything else is closed and changes nothing. An accepted
   connection replaces the current one, which the host closes. Of the connections that have
   not answered yet the host keeps only the newest.

   A host that lost its daemon and starts one (spec §6.8, rate-limited) starts the newest daemon
   build installed for its channel (builds ordered by (installed, name)), never its own build's
   when a newer one is installed: after a `stop_daemon` `hand_over` (client.md "Daemon control")
   a host of the old build cannot bring the old daemon back before the client starts the new one
   (ADR-115 "Hand-over").
3. The host sends `status` (`host::HostStatus`): its kernel session ID, whether the kernel was
   launched, the next reliable sequence number, the terminal size, **the run handed to the
   kernel and not yet finished** (started or not), and **the last input sequence number
   applied**. Then it opens its input window with `credit`.
4. The daemon sends `ack` (everything its store holds) and opens its output window with
   `credit`. A fresh host then gets `launch`.

## Messages

| Daemon → host | Purpose |
|---|---|
| `launch` | Start the kernel from a launch spec and size; `raw_run` names the one run of a Raw launch, which counts as handed over, or (1.1) the fallback run of a Full or Prompt launch (see "Fallback to Raw level") |
| `submit_run` | Hand the next run's exact text to an idle kernel |
| `input` | An input event for the running run, with its per-session input sequence number; the host encodes it with the current modes (spec §5.5) and drops it if that run is no longer running or the number is not above the last applied; (1.2) also modifier and media keys |
| `resize` | The terminal size in effect. A Prompt-level bash kernel may apply it up to 2 s *(tunable)* late, while bash has not yet taken a pasted run (see "Prompt level") |
| `interrupt` (run) / `terminate` / `kill` | Spec §6.7 |
| `watch_screen` | Start or stop sending a run's live screen |
| `complete` (1.1) | A question for the kernel's completion system: `req`, the text before and after the cursor |
| `clipboard_decision` (1.2) | The daemon's verdict on the kernel session's OSC 52 writes, on every connection and when it changes |
| `translate_path`, `resolve_link` (1.3) | A question about a path in another environment, or the file a `file:` URI names: `req` and the path or URI |
| `credit`, `ack` | Flow control and durability |

| Host → daemon | Purpose |
|---|---|
| `kernel_hello` * | Kernel ready, at the level achieved (Full or Prompt; spec §4.2 fallback; 1.1: Raw, then `run_started` for the fallback run); 1.3: a WSL2 kernel's user and shell, or its fallback mode and why |
| `run_started` * / `run_finished` * | Run boundaries: from verified markers at Full level, from the shell's prompt markers at Prompt level (unverified, see "Prompt level"); (1.1) the bytes of type-ahead discarded before the run as its start marker (Full) or the prompt before it (Prompt) counts them (spec §4.4 item 4); final status, cwd, alternate-screen use |
| `output` * | Lines (segments, and "cleared here" marker lines, spec §5.3) appended to a stream (a run, startup output, or a numbered burst of background output), with the first line's index |
| `kernel_exited` * / `spawn_failed` * / `kernel_lost` * (1.3) | Spec §6.6 final states: `Ended`, `Failed`, `Lost` with its reason |
| `screen` | Live-screen updates while watched |
| `completions` (1.1) | The answer to `complete` with its `req` |
| `clipboard_write` (1.2) | A program asked to write the clipboard (OSC 52) |
| `crop_asset_part` * , `crop_item` * (1.3) | What a producer submitted on the kernel session's CROP endpoint: an asset in parts, then the item that names it |
| `path_translated`, `link_resolved` (1.3) | The answers to `translate_path` and `resolve_link` with their `req` |
| `status`, `credit` | Connection state and flow control |

\* reliable (see below).

## Reliability

Reliable messages carry `seq` 1, 2, 3, … for the host's whole lifetime; all others carry 0.
The daemon acknowledges `through_seq` only once everything up to it is durable (lines are
acknowledged after they are flushed, spec §10.2), and **its store persists the acknowledged
`through_seq` atomically with the data it covers**. The host keeps every unacknowledged
reliable message within its budget (8 MB, spec §10.3; beyond it the host stops reading the
pseudoterminal and the program blocks). After a reconnect the daemon acknowledges what its
store holds and the host resends the rest in order; the daemon ignores duplicates and treats
a gap as a protocol error (`host::ReliableReceiver`). Line indexes make resent output
idempotent.

## Resume after a daemon restart

Daemon → host commands are not resent by the protocol. The rules that make a restarted daemon
safe:

- The daemon **commits a queued run to its store before it sends `submit_run`** for it, so a
  daemon crash never loses a run the kernel may execute.
- The daemon sends no `submit_run` before it has received every reliable message below
  `status.next_seq`, so it knows which runs started and finished meanwhile.
- `submit_run` for the run the host handed over last is **ignored**: a daemon may repeat it
  for the run it believes is in progress, and the run never executes twice (spec §3.6 "No
  hidden replay"). `submit_run` for another run while one is in progress is a **protocol
  error** (`host::HandedRun`).
- Input sequence numbers **continue from `status.last_input_seq`** (spec §4.6, one monotonic
  order per kernel session); the host ignores a number that is not above the last applied, so
  no event is typed twice (`host::InputSequence`).
- After a (re)connection the host sends **no `screen` until it receives `watch_screen`**
  (`host::ScreenWatch`).

## Completion (1.1)

Spec §4.8; the client side is in `client.md` "Completion". The daemon sends `complete` only on a
1.1 connection, with a `req` that is non-zero and unique on the connection. The host answers
every `complete` with exactly one `completions` of the same `req`, on the connection it came
from (`host::CompletionQuery`, `host::CompletionReply`):

| The host's situation | Its answer |
|---|---|
| A run is handed to the kernel (started or not), or the kernel is still answering an earlier `complete` | `busy`, at once: completion code never runs during a run (spec §4.8) |
| The kernel cannot complete (Prompt or Raw level, no `complete` in its `hello` capabilities) | `unavailable`, at once |
| Otherwise | K-0 `complete` to the kernel; `answered` with its items when it answers |

Items are the kernel's (source `kernel`), in the shell's order, each replacing the K-0
`replaced` text at the end of `before` (its byte length), at most 4,096 and cut to fit a frame
(`truncated`). When the kernel's `replaced` is not the end of `before`, its items cannot be
placed: the host answers `answered` with no items. The host makes descriptions one line
(`completion::sanitize_description`) and drops items with control characters or beyond the
length bounds.

**Who abandons what, and when.** Nobody abandons a question the kernel is working on by
waiting: a kernel cannot be stopped in its completion code by a deadline. The daemon stops
*waiting* at its deadline and answers its client without the kernel (Console's own completions
are bound by the same deadline); when the kernel's answer arrives later the daemon drops it by
`req`. The host holds a `submit_run` that arrives while the kernel completes and hands the run
to the kernel as soon as it has answered: the run is never dropped, reordered, or run twice,
and it waits only as long as the kernel is busy. Meanwhile further `complete`s are answered
`busy`. An answer to a question asked on an earlier connection is dropped by the host.
`complete` and `completions` carry `seq` 0 and use no credit (one answer per question, each
within a frame).

**The way out of a completion that never ends** is `interrupt` of the held run: the host
interrupts the kernel's completion (Ctrl-C to the kernel) and withdraws the run, which is never
given to the kernel and ends `INTERRUPTED` with `run_finished` and no `run_started`. The kernel
tells the host it is idle again either with a `completions` for that `req` (an empty one after
an interrupt) or with K-0 `ready` (bash's completion functions see the Ctrl-C and return to the
loop, which sends `ready`); the host treats either as the end of that completion, and the next
`submit_run` goes to the kernel then. PowerShell cannot stop a running `TabExpansion2` (its
console host stops no pipeline inside `PSConsoleHostReadLine`): there the completion runs to its
end and answers late (dropped by `req`), and a completion that never ends needs `terminate` or
`kill`.

## Fallback to Raw level (1.1)

Spec §4.2: when a Full or Prompt kernel's integration does not come up (an execution policy, a
broken profile), the session continues at Raw level: the whole session is one live run.

- **The daemon names the run in advance.** Every `launch` of a Full or Prompt kernel on a 1.1
  connection carries `raw_run`: the kernel's fallback run, which the daemon allocates with the
  launch and **records durably with the kernel session before it sends `launch`**
  (`KernelSessionInfo.fallback_run`, `KernelSession::with_fallback_run`; restored by
  `KernelSession::restore`), so a restarted daemon recognises the run. A Raw `launch` names its
  one run as before. `host::launch_command` builds the `launch`: it names a fallback run only
  where `host::supports_fallback` (a 1.0 host's launch rule refuses `raw_run` for Full and
  Prompt); a launch without one never falls back this way.
- **The host falls back by itself.** It sends `kernel_hello` with level RAW, then `run_started`
  for the fallback run, with no daemon message in between, so it works while no daemon is
  connected. The output after the fallback point belongs to that run, and so do **the rows on
  the screen at that point** (they show what the shell waits for, such as a question in a
  profile); lines that had scrolled off the screen before it stay startup output. The run gets
  no `run_finished`: it ends with the kernel (`kernel_exited`). `status.run` names it from then
  on, like any handed-over run.
- **Prompt level first, where the shell has it.** A Full-level kernel whose shell marks its
  prompt when its kernel cannot run (PowerShell: a kernel that finds no channel, a closed one,
  or a language mode that forbids it marks the user's prompt instead) does not go to Raw level
  at once: once the host gives up on the kernel (the hello timeout, a channel that ends) it
  closes the channel and waits for the shell's first prompt (another hello timeout). A prompt
  the shell marked while the kernel was still starting never ends the kernel's start by itself
  (a profile can print one); if nothing was shown after it, it is taken as that first prompt
  once the host has given up (and counts once it settles, see "Prompt level"). At that
  prompt the session continues at Prompt level (`kernel_hello` PROMPT, see "Prompt level"); if
  no prompt comes either, at Raw level as above. A Prompt-level launch whose shell shows no
  prompt in time falls back to Raw level the same way.
- **No fallback run, no timeout.** A launch without `raw_run` (a 1.0 daemon) has nothing to
  fall back to Raw level with: the host does not give up on a slow kernel. It keeps the channel
  open, and the kernel comes up at Full level whenever it says hello (or the session stays
  without a level until the daemon ends it). A kernel that says it is not K-0, a channel that
  ends, or a failed `rebind` still ends the Full-level start. A shell with Prompt level to
  continue at (PowerShell) gets the hello timeout even then: a kernel that cannot use its
  channel (ConstrainedLanguage) never says hello, and its prompt no longer ends the wait.
- **A daemon below 1.1 does not adopt a host that has fallen back:** it could not read
  `kernel_hello` RAW. A host that has fallen back accepts only a `hello_ack` of 1.1 or later
  and treats any other like one of a version it does not speak (the connection is closed, the
  current one keeps the session).
- **The daemon** applies `Hello(Raw)` to the kernel session, which is then `Busy` with the
  fallback run without a dispatch (`Applied::FellBack`). The commands queued meanwhile cannot run
  there: they are **withdrawn**, which means exactly what it means for the queued runs of an
  ended session (`Termination::never_started`): each ends `INTERRUPTED` without starting, and
  nothing re-executes it. The daemon creates the fallback run's record when it handles the
  fallback; `submit_run` never names it. The fallback run is not a command: it has empty text
  and no entry in Console's history (like the run of a Raw launch).

## Prompt level

Spec §4.2, §4.9, ADR-102: cmd.exe and Git Bash (and a PowerShell whose kernel did not start)
have no kernel channel. Their prompt writes Console's prompt markers (`console_kernel::marker`:
`A` with the status of the line before and the type-ahead the prompt dropped, the directory as
OSC 9;9, `B` at the end of the prompt; Git Bash also `C` after an accepted line). No message
changes; what the host does:

- **Whose prompt.** bash's and PowerShell's markers carry the session's nonce (a random value
  the integration keeps where no program sees it); a marker without it is no boundary. cmd can
  keep no nonce (its `PROMPT` is in the environment of every program it starts), so a cmd
  prompt counts only once it has settled: its `B` is the last thing the terminal showed, and
  the terminal then shows nothing for 150 ms *(tunable)* (the console host's own sequences,
  such as its cursor-position query, are not shown text; the prompt's own text shown again, a
  repaint, is no other text). A cmd prompt with other shown text after it (a batch file's
  echoed commands, a printed file, a program's question) is no prompt; its rows are output.
  The host learns the nonce from the first bash or PowerShell prompt that settles the same way
  (start-up output that looks like a prompt and is followed by a question teaches nothing);
  later prompts with it count at their `B`.
- **Start.** Everything before the first prompt is startup output. When the first prompt
  counts (once settled) the host sends `kernel_hello` PROMPT with the prompt's directory; the
  wait for it (with a fallback run: the hello timeout, then Raw level) goes on until then. A
  launch spec that asks for Full level of a shell that has only Prompt level on this host
  (cmd.exe, Git Bash) runs at Prompt level: `kernel_hello` names the level achieved.
- **`submit_run`.** The host types the run only at a prompt that counts, once the terminal has
  shown nothing for 150 ms after it (shown text after a bash or PowerShell prompt starts the
  wait again; after a cmd prompt, only the next prompt does): one bracketed paste and Enter when
  the shell has bracketed paste on, otherwise one line and Enter at a time, the next at the
  shell's next prompt or at its continuation prompt (cmd `More? `, PowerShell `>> `) once that
  is the last thing shown and the terminal is quiet. `run_started` goes out when the text is
  typed, with the type-ahead count of the prompt before it. Live input for the run before that
  waits in the host and is written after the text.
- **Output.** The prompt itself is no output; what the terminal shows from `A` is held and
  dropped with the prompt, or output after all if `B` does not follow within 2 s *(tunable)* or
  the cmd prompt does not settle. The shell's echo of the typed text is no output: lines that
  end with a typed line, and with `C` everything up to it. For cmd and PowerShell the run's
  output starts at its echo (a line typed ahead that ran first belongs to the stream before).
  What the terminal shows while the shell sits at its prompt is background output, except the
  prompt's last line drawn again (its `B` with the session's nonce once more, as readline does
  on a resize). After a resize bash's next paste waits for the 150 ms quiet again and comes after
  a space and a backspace (readline under MSYS2 handles the resize only once it reads typed
  text); a resize that comes while bash has not taken a pasted run (no `C` yet) waits until it
  has, at most 2 s *(tunable)*.
- **`run_finished`** follows the prompt after the run's last line, once it counts, with its
  directory: `INTERRUPTED` if the host interrupted the run, or a Ctrl-C key it wrote ended it
  (see "Interrupt and input"); `UNKNOWN` if the shell never showed
  that it took the run (no `C` from bash, no echo from cmd or PowerShell by the time it sits
  quiet at a prompt) or reports no status (cmd, spec §3.4); else the status the prompt marker
  carries.
- **`interrupt`** of a typed run is Ctrl-C; of a run not typed yet, it withdraws the run
  (`INTERRUPTED` without `run_started`, nothing typed).
- **`complete`** is answered `unavailable` at once (the daemon completes from Console's own
  history and paths, spec §4.2 table).
- **Trust.** The markers carry no per-run token, so the boundaries are unverified: the daemon
  shows every run of a Prompt-level session as unverified (`KernelLevel::verifies_runs`). The
  nonce keeps a program from ending a bash or PowerShell run; a cmd prompt printed by a program
  that then reads the terminal without showing anything (`set /p x=` with no question), or
  shows its question only after the quiet period, does settle, and the next run is typed into
  that program: the gap cmd leaves.

## Keys (1.2)

Spec §5.5; the client side is in `client.md` "Keys". Host protocol 1.2 carries in `input` the
modifier keys (left and right Shift, Control, Alt, Super) as keys of their own, the media keys
(`NamedKey` 50 to 70), and two fields of a key event: the character the key produces with Shift
on the current layout (`shifted`) and its Windows virtual-key code (`windows_vk`).

- **The daemon sends a named key of 1.2 or later only to a host of 1.2 or later**
  (`host::supports_input`): a host below 1.2 cannot decode it and would end the connection. For
  such a key and such a host the daemon sends nothing, assigns no input sequence number, and
  answers its client `UNSUPPORTED`. The two fields need no such care: a host below 1.2 ignores
  them and encodes the key as before.
- **What the host makes of them** (`console_terminal::input`, rules 17 and 18): modifier keys
  only under the kitty keyboard protocol with report-all-keys, with the key's own modifier set
  on a press or repeat and cleared on a release; media keys as `CSI number u` once the program
  set disambiguate or report-all-keys; nothing in legacy, modifyOtherKeys, or win32-input-mode
  encoding. A named key the host does not know (`NamedKey::Other`, of a later minor) decodes
  and produces nothing. `shifted` is the shifted alternate of the kitty keyboard protocol's
  report-alternate-keys (rule 11), and `windows_vk` the virtual key of a character key's
  win32-input-mode record (rule 13).

## Clipboard (1.2)

Spec §5.6, §12.2; the client side is in `client.md` "Clipboard". The host answers no OSC 52
read. An OSC 52 write becomes a `clipboard_write` (`console_domain::clipboard::ClipboardWrite`:
the run in progress or none, the clipboard and/or primary selection, the text decoded from
base64 and made valid UTF-8, at most 768 KiB, without NUL, empty to clear).

- **Only on 1.2 connections** (`host::supports_clipboard`): a daemon below 1.2 would end the
  connection for it, so a host connected to one reports no write (it holds the newest, as
  below). A daemon of this build accepts `clipboard_write` on every 1.2 connection and never
  ends a connection for one.
- **The daemon is the one authority, from its own setting.** A `clipboard_write` carries no
  decision and no policy: the daemon decides from its own clipboard setting for the workspaces
  that show the surface (Ask, Allow, Deny; the strictest; default Ask) and the user's answer
  (`console_domain::clipboard::ClipboardSession`, client.md "Clipboard"). It sends its verdict
  as `clipboard_decision { verdict }` (`ClipboardVerdict`: ALLOW, DENY, UNDECIDED; an
  unspecified or unknown value reads as UNDECIDED, never as an allow): on every connection of
  1.2, UNDECIDED when it holds none; whenever the verdict changes; and UNDECIDED after it
  dropped the write that asked because no client of 2.2 was there to ask (the session stays
  undecided). A verdict lives in the daemon's memory for the kernel session's life: a daemon
  that restarts holds none and asks again, as intended.
- **The host keeps no verdict of its own** (`host::ClipboardGate`). On every new connection it
  forgets the verdict it heard and holds at most one write, a newer one replacing it, until it
  hears the daemon's. On UNDECIDED it reports one write, the question (the one held, if any),
  and holds at most one more until the next verdict; on ALLOW it reports the one held and every
  later write; on DENY it drops the one held and reports none.
- **The daemon's bounds.** At most one open question per kernel session; writes that arrive
  while it is open replace one held write and are never asked about; after an allow only the
  client that allowed gets writes (client.md "Clipboard": one writer per machine), at most two
  of a kernel session on their way to it, one in its queue and one waiting, a newer one
  replacing that one. A program that writes in a loop floods neither the daemon nor a client.
- **Data, not control:** seq 0 (never resent after a reconnect), counted against the daemon's
  credit, consumed on receipt (`Consumption::Now`): the daemon passes it to clients or drops it
  and never stores it. A write waiting for credit is held the same way: one, the newest.

## Rich output (1.3)

Spec §9.1, §9.5, §12.1; ADR-115; the client side is in `client.md` "Typed output items and
assets", the producer side in `crop.md`. The session host serves its kernel session's private CROP endpoint (ADR-115: a named
pipe with a user-only DACL and first-instance creation on Windows, a Unix socket in the `0700`
runtime directory on POSIX, a socket inside the distribution relayed by the agent for WSL2), with
a per-session token that is never stored and ends with the session. It reads what producers
submit, validates it (`console-crop`), and relays it:

- **`crop_asset_part`** (`host::CropAssetPart`): an asset in parts in order, each 1 byte to
  768 KiB, `offset` the sum of the earlier parts, `size` at most 100 MB and `media_type` (the
  producer's, `image/png`) valid, both the same in every part; the part that reaches `size`
  completes it. The asset ID is the host's (a UUIDv7).
- **`crop_item`** (`host::CropItem`): an item after the assets it names: its ID (the host's), the
  run in progress when the producer submitted it (a run of this host's kernel session; none: the
  daemon attaches it to an `Output` cell, client.md "Where an item goes"), kind and schema
  version, the whole fallback text and the payload (together at most 1 MB, so the message fits a
  frame), the state, up to 16 asset references, the producer's PID from the endpoint's peer
  credentials, and when.
- **The host encodes only valid messages.** An invalid or oversized submission becomes an ERROR
  item, never a refused message (`CropItem::sanitized`, applied by the encoder): it keeps its ID,
  run, time, and producer; its fallback text loses control characters but tab and line feed and
  is cut to 1 MB; its kind stays when valid and is otherwise `console.error`; it has no payload
  and no assets, and its reason says why. An asset part that fails `CropAssetPart::validate` is
  never encoded (`TryFrom<&CropMessage>` refuses it): its asset stays incomplete, so the item
  that names it becomes an ERROR item at the daemon.
- **Reliable, ordered, credited, on 1.3 only.** Both carry `seq` in the one reliable sequence, so
  they are acknowledged once durable, resent after a reconnect, and ordered with the run events:
  an item submitted during a run comes before that run's `run_finished`. Both count against the
  daemon's credit and are consumed once the daemon has written them (`Consumption::WhenFlushed`),
  or at once as a duplicate. When the host's 8 MB budget is full it stops reading the endpoint as
  it stops reading the pseudoterminal, so a producer blocks instead of growing memory. **Below
  1.3 nothing a producer submits enters the reliable sequence** (`host::supports_crop`): a daemon
  below 1.3 could not decode it, and the run events behind it must never wait for it. While its
  connection, or with none its last one, is below 1.3, the host's endpoint answers each
  submission "unavailable" and keeps nothing. A host that holds an unacknowledged CROP message
  (taken under a daemon of 1.3 that then went away) accepts only a `hello_ack` of 1.3 or later,
  and treats another like one of a version it does not speak, as a host that has fallen back to
  Raw level does for 1.1: the old daemon of a rollback never sees a message it cannot read.
- **The daemon validates again** (`host::CropReceipt::read`: `CropMessage::try_from`,
  `CropItem::validate`; spec §12.1: untrusted). It checks an OK item of a kind it knows against
  that kind again (`console_crop::message::check`, with the assets the item names) and stores
  the canonical payload; an item that fails becomes an ERROR item that keeps its fallback text.
  It stores items and assets (assets content-addressed, within their quotas with item contents,
  client.md "Asset quotas"), and turns an item into a descriptor of the
  document (`CropItem::descriptor`, `Document::add_item`), in a delta with its target's record.
  It **acknowledges every CROP message in the sequence and never makes one a protocol error**:
  one it still finds invalid (a host of another build or limits, a bug) it drops (`CropReceipt::
  Drop`, logged without content); so is an item whose run or `Output` cell is gone (resent after
  a restart, the cell deleted meanwhile), or whose run is not one of this host's kernel session
  (`Document::add_item` refuses both: the daemon checks that a run a host names belongs to that
  host's session, so a host of a restarted session cannot attach to the earlier session's runs).
  So no producer can wedge its session.
- **Assets belong to their session** (`CropItem::with_assets_checked`, `host::UploadedAsset`). The
  daemon keeps an asset for the kernel session whose host connection sent its parts. An item may
  name an asset only when that same session uploaded it completely, with the size and media type
  the item gives; otherwise the item becomes an ERROR item without assets or payload. An asset
  still incomplete when an item naming it arrives, or when its kernel session ends, is dropped,
  and `fetch_asset` never serves an incomplete one. An upload counts its whole size against the
  quotas from its first part on; one beyond a quota, or beyond the 16 a session may have
  unfinished, is refused, one that receives no part for 60 s is given up, and the item that names
  it becomes an ERROR item.
- **Uploads survive a daemon restart.** Before the daemon acknowledges asset parts it flushes
  them to the upload's file and records how far the upload is in the same commit as the
  acknowledged sequence number (`console_store::PendingAsset`). The next daemon goes on from
  there: it cuts the file back to what was recorded and hashes it again, skips a resent part that
  ends where the upload already is, and takes the parts after it.

## Paths and links (1.3)

Spec §13.4; the client side is in `client.md` "Paths and links". The daemon asks
`translate_path` (`host::PathQuery`: a path and the environment wanted) and `resolve_link`
(`host::LinkQuery`: a `file:` URI a program in the session printed) only on a 1.3 connection
(`host::supports_paths`), with a `req` that is non-zero and unique on the connection. The host
answers each with exactly one `path_translated` or `link_resolved` of the same `req`, on the
connection it came from (`host::PathAnswer`, `host::LinkAnswer`):

| The host's session | Its answer |
|---|---|
| A WSL2 session with its agent | The agent's answer from inside the distribution (`wslpath` rules; the distribution's automount root): OK with the path (for a link, the path in the distribution and its `\\wsl.localhost\<distro>\…` form), or NONE when the path or URI has no form there |
| Any other session | UNAVAILABLE, at once (the daemon translates host paths and resolves host links itself) |

Not reliable, no credit (one answer per question, each within a frame). The daemon stops waiting
after 2 s *(tunable)* and drops a later answer by `req`; an answer to a question of an earlier
connection is dropped by the host. A resolution of a later minor reads as UNAVAILABLE.

- **Absolute paths, passed as data.** A path asked about is absolute
  (`EnvPath::check_absolute`, checked in `PathQuery`'s conversions both ways): a relative or
  option-like path (`-u`) never reaches the agent. The agent runs `wslpath` with the path as one
  argument after `--`, never through a shell.
- **Bounded.** The daemon keeps at most 16 questions outstanding per host connection
  (`host::MAX_PATH_QUESTIONS`, *tunable*) and answers a client's question beyond them `BUSY`, so
  no client can make a distribution start `wslpath` without bound.
- **Links are local files.** A `link_resolved` of OK names a `host_path` that is a file of this
  machine (`client::ResolvedLink::validate`): never a network or device path, and
  `\\wsl.localhost\<distro>\…` only for the session's own distribution. The host encodes a
  resolution that fails this as NONE (`TryFrom<&LinkAnswer>`), and the daemon refuses one on the
  wire and checks that `path` is in the session's distribution (`ResolvedLink::check_for`).

## WSL2 identity and fallback (1.3)

Spec §6.10. A WSL2 session's `kernel_hello` says how the kernel runs (`host::WslKernel`, which
the daemon keeps with the session and clients see as `KernelSessionInfo.wsl`, client.md "WSL2
kernels"):

- **Through its agent:** `wsl` names the distribution's user the kernel runs as and that user's
  default shell from `/etc/passwd` (`host::WslIdentity`), as the agent found them. What the
  distribution reports is untrusted (spec §12.1): the user is 1 to 256 bytes without control
  characters and the shell an absolute POSIX path; the host drops an identity that fails this
  before it encodes the reliable hello, and a daemon that still finds one invalid (a host of
  another build, other limits) reads it as absent: it never refuses the reliable hello for it.
- **In fallback mode** (`wsl.exe` itself under ConPTY, at Raw level): `fallback` names the mode
  (`WSL_FALLBACK_MODE_WSL_EXE`, the only one) and why the agent was not used
  (`WslFallbackReason`: no agent ships for the machine, another architecture, the user is root,
  the check, the install, a directory or file that is not private, a checksum mismatch, a start
  that failed). It comes with level RAW and without `wsl`. A mode or reason the daemon does not
  know (a later host's), or `UNSPECIFIED`, reads as a fallback for an unknown reason: never a
  malformed hello. A fallback that also names an identity is malformed.

Both are absent for a host kernel and from a host below 1.3, whose hello a daemon of 1.3 reads
as before; a daemon below 1.3 ignores them. Every hello of a WSL2 kernel carries them, also the
Raw one of a fallback run. The host also answers path and link questions through the agent only
for a kernel that runs through it ("Paths and links (1.3)").

## A lost kernel (1.3)

Spec §6.6 `Lost(reason)`, §6.8 "WSL VM shutdown". `kernel_lost {reason, at_ms}` ends the session
like `kernel_exited` and is likewise the host's last reliable message: after the output the
kernel wrote (the host waits for the end of its terminal's output, "End of a session"), the run
in progress ends `INTERRUPTED`, and the daemon records `Lost(reason)` and appends the "Session
ended" notice (client.md). Today the host sends it for one reason: `WSL_STOPPED`, when a WSL2
kernel's agent went away without reporting its kernel's exit (`wsl --shutdown`, the VM stopped or
crashed; a protocol violation or a failed write to the agent is no loss, the host ended the agent:
`kernel_exited` with an unknown exit).

`kernel_lost` is a message of 1.3: the host puts it in the reliable sequence only while the
current daemon connection, or with none the last one, negotiated 1.3; otherwise it reports the
same end as `kernel_exited` with an unknown exit, which every daemon reads. While a `kernel_lost`
waits for its acknowledgement the host accepts no daemon below 1.3, as for CROP messages
("Versions").

## Versions

The negotiated version applies to the whole connection. A host sends `crop_item`,
`crop_asset_part`, `path_translated`, and `link_resolved` only on a 1.3 connection, and the daemon
`translate_path` and `resolve_link` only there. A receiver below 1.3 cannot decode them, so a
peer offers 1.3 only once it serves them: a daemon that negotiated 1.3 must store items, and a
host that negotiated 1.3 must answer path questions. This build's daemon and hosts do, and speak
1.3 (`host::DAEMON_SUPPORTED`, `host::HOST_SUPPORTED`); with a peer of an earlier build they
negotiate the highest version both speak. A host of this build that meets a daemon below 1.3
answers producers "unavailable" from its CROP endpoint and lets nothing of CROP into its reliable
sequence ("Rich output (1.3)"), and while it holds an unacknowledged CROP message or
`kernel_lost` from an earlier 1.3 connection it accepts no daemon below 1.3. The fields of 1.3 in
`kernel_hello` (`wsl`, `fallback`) are ignored by an earlier daemon; `kernel_lost` never reaches
one ("A lost kernel (1.3)").

## Interrupt and input

`interrupt` is **not ordered with input**. Input is written to the pseudoterminal in order, as
the terminal takes it; `interrupt` is written (Ctrl-C) on a path of its own, as soon as the host
handles the message, so that it reaches a program whose terminal takes no input. Input sent
before an `interrupt` may therefore reach the terminal after the Ctrl-C. A daemon that needs
earlier input written first waits until that input's credit has returned (credit returns when
the bytes are written). An `interrupt` while another one still waits to be written is merged
into it.

A **Ctrl-C key in `input`** (the C key with Control, which the host writes as the byte 0x03 or
as a win32-input-mode record of character 3; a pasted U+0003 is removed and is none) reaches
the run's program like any key (spec §3.5). Many programs take it and go on (a REPL, an
editor, a pager, `ssh`), so it makes the run `INTERRUPTED` (spec §4.4 item 5), at Full and
Prompt level, only when the run's status says a Ctrl-C ended it (130, or Windows'
STATUS_CONTROL_C_EXIT, -1073741510), or when the run ended within 1 s *(tunable)* of the last
Ctrl-C key with no other key after it, whatever its status (a program that catches the
interrupt, prints a summary, and exits 0 or 1; cmd, which reports none). Otherwise the status
the run ends with stands.

## End of a session

- **Reading after the kernel's exit.** When the kernel exits, the host ends its terminal's
  output (Windows: closes the pseudoconsole; POSIX: hangs up the kernel's process group) and
  keeps taking output until the terminal reports its end, for at most **5 s** *(tunable;
  spec §6.7)* of time in which the host takes output. Time in which it takes none (no credit,
  or the budget is full because no daemon acknowledges) does not count, so output the kernel
  wrote before it exited is never cut while it waits for a daemon. After the grace the host
  kills the kernel's containment and treats the terminal as closed (a process outside the
  kernel's process group, such as a background job of an interactive shell, can hold a POSIX
  terminal open forever). Then `kernel_exited` follows the last `output`.
- **Exit.** The host exits once the session has ended (`kernel_exited`, `kernel_lost`, or
  `spawn_failed`, or the daemon ended an unlaunched session) and the daemon has acknowledged
  everything; frames already queued for the daemon are written first, each whole, for at most
  5 s.
- **The daemon's view.** `kernel_exited`, `kernel_lost`, and `spawn_failed` are the last
  reliable messages. Once a daemon has acknowledged one of them, the end of the connection is
  the normal end, even inside a frame: on Windows a named-pipe write still in flight when the
  host exits is cancelled, so the host's last frame (nothing reliable follows the end) may be
  cut off or lost. Before that acknowledgement a connection that ends inside a frame is an error
  (`consoled::hosts::Link::session_acknowledged`).

## Program-controlled text

Working directories (the shell's, OSC 7) and titles (OSC 0/2) come from the programs in the
session and are untrusted; a POSIX directory name may even hold a newline. Before encoding a
reliable message or a screen update the host **drops a path that fails validation** (it becomes
unknown) and **sanitizes a title** (control characters removed, at most 1,024 characters,
`limits::sanitize_title`). `From<&HostEvent>` and `From<&ScreenUpdate>` do this, so the daemon
never has to refuse a reliable message, and a program cannot wedge its session.

## Flow control

Credit bounds data, never control, and is a **bounded window** per connection.

- **Counted:** `output`, `screen`, (1.2) `clipboard_write`, and (1.3) `crop_item` and
  `crop_asset_part` against the window the daemon grants the host; `input` against the window the
  host grants the daemon. A message counts its encoded length (frame header excluded).
  A CROP message the daemon drops (invalid, or its target gone) is consumed at once.
- **Exempt:** everything else — `launch`, `submit_run`, `resize`, `interrupt`, `terminate`,
  `kill`, `watch_screen`, `complete`, `completions`, `clipboard_decision`, (1.3)
  `translate_path`, `resolve_link`, `path_translated`, `link_resolved`, `credit`, `ack`,
  `hello`, `hello_ack`, `error`, `status`, and the reliable run events. An interrupt or kill
  therefore reaches a program that reads no input.
- **Window.** The first `credit` on a connection opens the window, at least the frame limit
  (`host::MIN_WINDOW`, 1 MiB): the daemon opens 1 MB for output and screens (its §10.3 budget
  of output per kernel session held in its memory, not yet written to the store,
  `DAEMON_UNFLUSHED_BUDGET`), the host 1 MiB for input
  (`HOST_INPUT_WINDOW`: the most unwritten input it holds). The host opens its window right
  after `status`, the daemon right after its `ack`.
- **Returns.** Every later `credit` returns exactly the bytes the receiver has consumed since,
  promptly and in any size. A grant that would raise the sender's credit above the window, or
  data beyond it, is a protocol error (`host::Credit`, `host::Window`).
- **Consumed** means, per kind (`host::Consumption`, `host_data_consumption`,
  `input_consumption`):
  - `output`: its lines written to their chunk files and out of the daemon's memory, not
    necessarily durable yet (ADR-114), or discarded as a duplicate resent after a reconnect;
  - (1.3) `crop_item`, `crop_asset_part`: written by the daemon, or discarded as a duplicate;
  - `screen`: applied to the relay's screen state, on receipt;
  - `clipboard_write`: on receipt (passed on or dropped, never stored);
  - `input`: written to the pseudoterminal, or dropped because its run is not running or its
    sequence number is not above the last applied.

  So screens and resent duplicates never wait for a flush, and never exhaust the window.
- **Credit is not acknowledgement.** Returned `output` credit says only that the daemon no
  longer holds the lines in memory; `ack` alone says they are durable, and it follows the store
  commit that holds them (see "Reliability", spec §10.2). The host keeps every unacknowledged
  message within its 8 MB whatever credit it has, and resends after a reconnect what was not
  acknowledged. So under a flood the host runs a window ahead of the daemon's last write (which
  may itself wait behind a store commit), not of its last commit, and stops reading the
  pseudoterminal when either its credit or its 8 MB runs out. The daemon writes the lines of every half message of `output` (`WRITE_BYTES`,
  32 KiB; ADR-114 addendum, M3-07) and before every flush, and returns their credit once they are written, at the latest
  with the acknowledgement of the flush that publishes them (a commit for a new output cell or
  a run event returns the credit of lines not written yet with its `ack`).
- **Bounded and live.** Outstanding credit never exceeds the window, so the receiver never
  holds more than its budget; and a blocked sender always gets its whole window back, which
  fits any frame, so it never stalls forever (property test
  `credit_stays_within_its_window_and_never_stalls`: random message sizes up to a frame,
  random consumption, reconnects).
- **Reconnect.** Credit starts at zero on every connection; a receiver opens a new window only
  once it holds nothing from an earlier connection.
- **Store failure.** A daemon whose store fails reports it and exits; it never keeps a host
  waiting for acknowledgements or credit it cannot give. A new daemon holds nothing and opens
  its window at once, and the host resends what was not acknowledged.
- A host without credit stops reading the pseudoterminal (output is never dropped) and keeps
  only the latest screen state; a daemon without credit holds its input. A reliable control
  message still waits for the reliable messages before it (their order matters), which wait
  only for credit the daemon returns as it writes their lines.
