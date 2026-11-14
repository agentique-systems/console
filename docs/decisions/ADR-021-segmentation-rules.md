# ADR-021: Segmentation rules the spec leaves open

Status: Accepted (2026-11-14) · Spec: §5.4, §5.5, §11.5, §13.1, Scenario M · Related: ADR-008
Origin: WP M1-01 (`console-blocks`) report and review.

## Decisions

1. **Unverified markers never affect verified structure.** A marker on the open channel
   (OSC 133/7) may open, close, and label only blocks of contexts on the open channel. It can
   never close, interrupt, evict, or relabel a block or shell context created on the verified
   channel (OSC 7711), whatever its `aid` or lack of one, and also not through the nesting
   bound. Verified markers may close unverified contexts nested inside their command.
   *Why:* otherwise any program that prints `ESC ] 133 ; A` can end the user's verified command
   block and discard its exit code (spec §5.4 rule 2, §13.1).

2. **Prompt-level integration (cmd.exe) produces command blocks.** A shell context that
   reports prompt boundaries but no output start (`A`, `B`, `D` without `C`) is *prompt-level*.
   The integration declares it on its markers (the cmd `PROMPT` string is Console's own), so
   segmentation does not have to guess. For such a context, `B` closes the Prompt block and
   opens a Command block with its output region; the region holds the echoed command line and
   the output; `D` closes it `Finished` with exit **unknown**. Command text stays absent (never
   inferred); the cwd from OSC 9;9 is attached as `Unverified` metadata.
   *Why:* spec §5.4's table and §11.5 say cmd has command blocks that "show exit unknown".

3. **`clear` typed as a command scrolls the next prompt to the top.** If a full clear (ED 2 or
   ED 3) happens during a command and no output follows it before the command ends, the clear
   is treated as a clear at the prompt: when the command ends, segmentation emits
   `ScrollPromptToTop`, so the next prompt is at the top of the pane. No block is deleted.
   A clear followed by more output (a TUI-style redraw) only clears that block's screen.
   *Why:* spec §5.5 item 4 lists `clear` under "at the prompt", and Scenario M requires it,
   although the shell runs `clear` as a command between `C` and `D`.

4. **Command text keeps line feeds and tabs.** Rule 5 ("control characters are stripped before
   display") removes C0/C1 controls except LF and TAB; CR LF becomes LF. Multi-line commands
   stay readable, and tokens do not fuse. Bidirectional and other format characters are a
   display concern handled by the UI (rendered visibly, never interpreted).

5. **Empty prompt blocks are not kept.** A Prompt block that received no output and led to no
   command is not added to the document (open lazily, or discard on close), so marker storms
   cannot grow the document without bound. The document also offers eviction of closed blocks
   for retention policies (spec §5.6 budgets).

6. **Block IDs come from the caller.** The segmenter takes an ID source, so a recorded input
   sequence replays to an identical document (tests, crash analysis).

7. **Marker shape.** `CommandLine { text, truncated }` carries ADR-008's truncation flag.
   Per-field trust lives in `console_blocks::CommandRecord` (`Labeled<T>`); the domain
   `CommandMeta` stays the trust-free display form.

## Consequences

- cmd.exe blocks contain the echoed command line inside the output region (accepted; the
  integration level is "Partial").
- A hostile program can still create and close *unverified* blocks at will; they are labelled.

## Amendments after the second review of WP M1-01 (2026-11-14)

- **§1, extended.** A verified boundary also closes open-channel contexts that are *siblings*
  of it, and a new verified shell closes every open-channel context, including an outer one
  whose command launched it (that command becomes `Interrupted`; its blocks stay in the
  document). This is accepted: only the session's top-level shell is injected, so a verified
  shell under an unverified one does not occur in practice, and the rule keeps one consistent
  owner of the timeline. Blocks from an SSH session inside a verified local command survive
  until the local command ends (tested).
- **§3, the `draws` hint.** `SegInput::Output { draws }` says whether the bytes changed what is
  visible (anything other than cursor movement and mode changes). The controller computes it
  from the VT screen; when it cannot, it passes `true`, which disables the clear-as-command
  rule for that command. The default is therefore safe but can make Scenario M fail silently:
  the session-controller work package owns a Scenario M test through a real ConPTY, and must
  reset the "cleared" state when a nested shell draws (open defect from the review: a clear,
  then a nested shell that draws, still scrolls at the outer command's end).
- **§5, wording.** A Command block may have no preceding Prompt block (a prompt with no text,
  nested shells, eviction). The UI must not assume one.
- **Both channels at once.** If a shell emits its own OSC 133 next to Console's OSC 7711
  (fish ≥ 4), the open-channel copies form a second, unverified context with order-dependent
  results. The fish integration must suppress or neutralise the native markers; decided in the
  `console-shell` work package and recorded in ADR-008.

## Amendment (2026-11-14): losing verification withdraws it from the whole session

Origin: WP M1-15 (rekey at hello, ADR-008 Amendment B) and its security review.

- **Rule.** When the session's authenticator declares the verified channel untrustworthy
  (`Poisoned`: a second or invalid shell announcement under the bootstrap token), **every
  block of that session's document that was labelled `Verified` becomes `Unverified`, closed
  blocks included**, and no later block of the session is labelled `Verified`. Content,
  command text, and exit codes stay as recorded; only the trust label changes, and per-field
  trust (`Labeled<T>`) is downgraded with it.
- **Why.** With a bootstrap token that programs started before the integration script can
  inherit (a PowerShell profile's children), such a program can announce itself first and be
  treated as the shell until the genuine script announces itself. Blocks created in that
  window must not stay labelled as verified once the conflict is known. This supersedes the
  earlier reading of §1 that a closed block's label is final.
- **Scope and limits (accepted, recorded):** this makes a conflict visible after the fact; it
  does not prevent the window before the genuine announcement, and it does nothing when the
  genuine script never announces itself. It also lets anything that holds the token strip the
  label from genuine history. A label is therefore an attestation that can be withdrawn, never
  a permanent property; anything that acts on `Verified` (automation, agent permissions, in
  M6) must re-check it at the time it acts.
- **Mechanics.** The engine relabels its document and emits one `VerificationLost` event with
  a reason; the protocol carries one document-wide operation (`DocumentOp.verification_lost`,
  contract C-1.3) instead of one change per block; snapshots carry the downgraded labels; the
  session's info shows the state and the reason. The session host revokes the authenticator
  when the shell exits and when no announcement arrived within a start-up deadline, so a
  token cannot be used later.
