# ADR-020: The Windows single-instance mutex name carries the user SID hash

Status: Accepted (2026-11-14) · Spec: §6.8 "Start and discovery" (the lock name includes the user's SID hash on Windows), §7.1

## Context

Spec v1.2 §6.7 named the Windows single-instance lock `Local\console-<channel>`; spec v2.0 §6.8 adopts the SID-hash form decided here. `Local\` is the
namespace of one logon session, not of one user. WP M0-02 and its review found two problems:

- Two users in the same logon session (`runas`, or an elevated and a non-elevated instance of
  different accounts) share the name: the second gets `AccessDenied` and cannot run a daemon.
- The channel grammar allows `dev-slot-1`, and the build wrapper's slot mutex is
  `Local\console-dev-slot-1`: a daemon on that channel would see "already running" during a build.

The named pipe already avoids both by embedding a hash of the user's SID
(`\.\pipe\console-<channel>-<user SID hash>`, spec §7.1).

## Decision

The mutex is `Local\console-<channel>-<user SID hash>`, with the same 16-hex-character SHA-256
prefix of the string SID that the pipe name uses. One function in `console-platform` produces the
hash for both.

## Consequences

- "One daemon per user per release channel" (spec §6.8) holds per user, as intended.
- Deliberate squatting by a same-session process is still possible; the first-instance pipe
  creation remains the real guard (spec §7.1, §12.2).
- An elevated and a non-elevated daemon of the same user still share the name. Elevated
  profiles run in a separate elevated daemon with its own endpoint and store (spec §12.4, F-046), decided with that feature.
