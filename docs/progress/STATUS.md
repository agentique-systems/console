# Console — status

Spec: `docs/spec/Console_Specification_v2.0.md`. Rules for workers: `docs/progress/wp/COMMON.md`.
History of the earlier architecture (spec v1.2): `docs/progress/archive-v1/` (removed at M0 exit).

## Milestone

**M0 — Foundations and spikes** (spec §17), started 2026-11-15.
Exit: every spike has a recorded result and decision; a fresh Windows machine with the
documented prerequisites can clone, build, test, and run a dev instance; `remote status` shows
nothing running.

## Settings

| Setting | Value |
|---|---|
| AWS profile / region | `agentique-lab` (SSO) / `eu-north-1` (cheapest EU region on 2026-11-15) |
| Budget | $150/month, AWS budget `console-build-farm` (tag `Project=console`), alerts 50/80/100 %; stop launching at $120 |
| Max EC2 instances / code-writing agents | 6 / 8 |
| Pushing to GitHub | Not authorised |
| Local builds | Bootstrap period only: one at a time through `scripts/cargo-slot.ps1`, no GPUI crates (human, 2026-11-15) |

## Contracts

| Version | Contents | State |
|---|---|---|
| C-2.0 | domain (§2), client protocol (§7), host protocol (§6.3) | being written (M0-02) |
| K-0 | kernel channel messages (§4.3) | being written (M0-04, Spike K) |

## Work

| WP | Title | Model | Depends | State |
|---|---|---|---|---|
| M0-01 | Salvage audit (read-only) | opus | — | dispatched |
| M0-02 | Contracts: domain, client and host protocols, codec benchmark | opus | — | dispatched |
| M0-03 | `cargo xtask remote`: EC2 build farm, images, guardrails | opus | — | dispatched |
| M0-04 | Spike K: kernel loops, kernel channel, contract suite | opus | — | dispatched |
| M0-05 | Spike V: emulator library | opus | — | dispatched |
| M0-06 | Spike E part 1: ConPTY fidelity | opus | — | dispatched |

Next (not yet briefed): workspace layout per §14 and retirements (after M0-01), store skeleton
(after M0-02), Spike H (after M0-02, M0-03), Spike I (after the Windows image and a desktop
session), daemon skeleton with autostart and detachment, pinned GPUI window, benchmark harness,
`cargo xtask ci` on EC2, fresh-machine check.

## Open questions for the human (default taken meanwhile)

1. Spec §21 product decisions. Default: the spec's proposed answers; licence stays
   `MIT OR Apache-2.0` as in `Cargo.toml`; elevated profiles after the beta security review;
   minimum OS Windows 10 22H2, macOS 13, Linux glibc baseline set in M0.

## EC2 resources alive

None (checked all regions 2026-11-15 17:45 UTC: no instances, volumes, snapshots, images,
Elastic IPs, NAT gateways, spot requests, or buckets).

## Cost

| Date (UTC) | Console month-to-date | Account month-to-date | Note |
|---|---|---|---|
| 2026-11-15 | $0.00 | $195 (incl. tax) | Account spend is earlier, non-Console usage (a c7a.8xlarge, ~85 h, gone); the human's own $100 budget is already exceeded by it |

Spot choice 2026-11-15: Linux arm64 c7g.4xlarge $0.0685/h; Windows m6i.2xlarge $0.409/h.

## Gates on main

Not yet run under spec v2.0.
