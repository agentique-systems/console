# ADR-110: Keep GPUI; close its text-input gaps with one small patch carried in `vendor/`

Status: Recorded 2026-11-18 (D-10, spec §19.1), from Spike I (M0-22, merged d613915); lead
decision; the human amended §8.4 accordingly the same day (spec v2.1 change 11).
Spec: §5.5, §8.1, §8.3–§8.5, §15.1, §19.2 Spike I
Evidence: `docs/progress/spikes/I.md` (EC2 Windows Server 2025 desktop runs 20261118-174839-69c4,
-180420-53cf, -181212-6728)
Related: ADR-016 (GPUI pin), ADR-105 (key encoding in the session host)

## Context

§8.1 keeps GPUI pinned and confined to `console-ui` and `apps/console`, and asks for a minimal
patch on the pinned revision where GPUI lacks a capability the spec requires. v1 had listed
gaps by reading the source (salvage §8.5, G1–G17) but never ran a real keyboard or input method.
Spike I ran 22 cases on a real Windows desktop: German, Polish (Programmers), and Swedish
layouts; the Microsoft Japanese, Simplified Chinese (Pinyin), and Korean IMEs; modifier sides;
UI Automation of an editable text field; a polite live region.

## Options

1. **Keep GPUI as pinned; work around every gap in Console code.** Not possible for three gaps
   (physical key, Pause/Scroll Lock/Num Lock, IME reconversion): GPUI drops the information
   before Console sees it.
2. **Keep GPUI with a minimal patch on the pinned revision, carried in the repository**
   (chosen).
3. **Another UI framework** (the D-10 alternative): not justified; every measured gap closes with
   a small patch or Console code.

## Decision

- GPUI stays at ADR-016's revision. `vendor/gpui_windows/` is upstream's crate at that revision
  plus `vendor/patches/gpui_windows.diff` (129 code lines: the key message accessor for the
  physical key, names for Pause/Scroll Lock/Num Lock, `WM_IME_REQUEST` reconversion), used
  through a root `[patch."https://github.com/zed-industries/zed"]`. The diff is offered upstream;
  an upgrade of the pin re-applies or drops it.
- Console code closes the rest: modifier sides and AltGr (from the key state, AltGr told apart
  from a real Ctrl+Alt), dead keys through the text path, no key release without its press, a
  hidden Win32 system caret at the text caret (emoji panel), a polite rate-limited live region
  through AccessKit.
- Windows text input goes through IMM32, as GPUI implements it: every IME case behaves as in
  Notepad. A TSF text store (estimated 1,500–2,500 lines, 3–5 weeks, and a change to GPUI's key
  dispatch) is not built.

## Consequences

- `console-ui` gains Windows dependencies on `gpui_windows` (pinned rev), `windows-core`, and
  `png` (examples); the workspace excludes `vendor/`. A clean Windows build of `console-ui`
  takes about 10 s longer (196 → 206 s).
- M1 ports the spike's live-cell rules and the system caret into the input editor and live
  cells, and drops `crates/console-ui/src/input/`'s byte encoding (§5.5, ADR-105).
- Not measured: Narrator/NVDA speech, dictation (no microphone on EC2), handwriting; Linux and
  macOS input methods (M3/M4).
- §8.4 named TSF on Windows; IMM32 meets every user-visible case run, so the human amended §8.4
  to "the platform's input method framework" (2026-11-18). A TSF text store is revisited only if
  a real case needs what it adds (document-aware conversion, input scopes).
