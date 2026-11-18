# ADR-016: GPUI is pinned to the upstream Zed release v1.28.1 by git revision

Status: Accepted (2026-11-14); build cost and toolchain compatibility to be confirmed by WP M0-07
Spec: §8.1 (GPUI, pinned revision, minimal patch), §8.5 (AccessKit), §12.2 (supply chain: pinned GPUI), §19.1 D-10
Validation of D-10 (text input, IME, AltGr, accessibility gaps) is Spike I: **pending** (needs an EC2 Windows desktop session).

## Context

The spec requires pinning an upstream GPUI revision. Scout findings (2026-11-14):

- crates.io `gpui` is 0.2.2 from 2025-10-22. It predates the per-platform crate split
  (`gpui_platform`, `gpui_windows`) and has no AccessKit support. `gpui_platform` and
  `gpui_windows` are not on crates.io. (https://crates.io/api/v1/crates/gpui)
- AccessKit support is merged upstream: zed PR #56065, merged 2026-05-27; Windows adapter via
  `accesskit_windows` in `gpui_windows`. (https://github.com/zed-industries/zed/pull/56065)
- Latest stable Zed is v1.28.1 (2026-11-11), commit `e8bc16acee5ae1937600d571d441c4b5d7b0d288`.
- There is no official standalone GPUI repository. `gpui-pre` (crates.io, weekly snapshots of
  Zed `main`, single third-party owner) and `gpui-ce` (diverging fork) exist.
- Zed's own `rust-toolchain.toml` pins Rust 1.98.1; this workspace pins 1.97.1 (already
  installed). GPUI has no `rust-version` field, so 1.97.1 compatibility is unverified.

## Decision

```toml
gpui          = { git = "https://github.com/zed-industries/zed", rev = "e8bc16acee5ae1937600d571d441c4b5d7b0d288", default-features = false }
gpui_platform = { git = "https://github.com/zed-industries/zed", rev = "e8bc16acee5ae1937600d571d441c4b5d7b0d288", default-features = false }
```

Only `console-ui` and `apps/console` may depend on GPUI. `deny.toml` allows this one git source.
The rev changes only through a lead-applied contract change with smoke tests.

## Rejected

- crates.io `gpui` 0.2.2: no AccessKit (required by spec §8.5), stale API.
- `gpui-pre`: no clone cost, but a third-party publisher and snapshots of `main`, not a release.
- `gpui-ce`: a fork that is intentionally diverging; not "upstream".

## Consequences

- One-off disk cost: the full Zed repository in `~/.cargo/git` (measured value in STATUS.md).
- Zed's `[patch.crates-io]` entries do not apply to consumers; WP M0-07 reports any breakage.
- If GPUI at this rev does not compile on Rust 1.97.1, the toolchain pin moves to 1.98.1
  (a download of about 0.7 GB), recorded here and in STATUS.md.
- Linux needs `wayland`/`x11` features on `gpui_platform`; macOS needs `font-kit`. These are
  selected per target in `console-ui`.
