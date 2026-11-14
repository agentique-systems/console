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
