# ADR-112: The daemon's write order: visible first, answered after commit

Status: Proposed 2026-11-20 (M1-04 review, fix round 1).
Spec: §6.4, §6.6, §7.2, §7.5, §10.2, §10.4, Scenario A
Code: `apps/consoled/src/storage.rs` (store thread), `apps/consoled/src/notebook/` (plans),
`apps/consoled/src/hub.rs`, `crates/console-store/src/operations.rs`

## Context

The daemon is the store's only writer (§2.2). A change is applied in memory under the hub's
lock and turned into a plan of store commits and effects (replies, host commands). One store
thread commits plans in order (§6.4). Four questions follow: when clients see a change, when a
request is answered, how a restart behaves when the daemon dies at the wrong moment, and when
the first-run setup happens.

## Decision

1. **Changes are visible before they are durable.** A delta is published to subscribers when
   it is applied, before its commit. This is safe because a daemon that dies before the commit
   is a new daemon instance to its clients: a new instance voids every sequence number (§7.2),
   so clients start again from a snapshot of what is stored. No client keeps a change that the
   store lost.
2. **Replies to mutating requests are sent only after their commit.** The reply is an effect
   of the plan, carried out after the store thread has committed everything before it. A
   client that has an answer can rely on the change being durable. Effects on hosts follow
   the same order: a run is committed as queued before its `submit_run`, an end is committed
   before `terminate`, and an interrupt waits behind the work already queued (so it never
   overtakes its run's `submit_run`). `stop_daemon` is the one exception: it answers
   `DaemonStopping` at once, and a crash before the commit leaves the kernels live in the
   store for the next daemon to find.
3. **`restart_kernel` answers at once** with the successor's session. The successor is
   stored and started only once the old kernel has ended. A daemon that crashes before that
   drops the restart: the old kernel is found again (or reported lost) by the next daemon, and
   the successor was never stored. The user restarts again.
4. **Durable operation IDs.** An operation ID and its answer are stored in the same store
   transaction as the change, for document and kernel operations. They are kept for the
   idempotency window, 5 minutes *(tunable)*, and pruned by time. A new daemon loads the
   unexpired ones, so a client that repeats an operation after a daemon crash gets the
   original answer instead of a second execution. High-rate streams (input, resize, pane
   state) are not recorded: they are not repeated by operation ID. The window is the
   in-memory one, 5 minutes plus `client::IDEMPOTENCY_MARGIN` (5:30). An ID reused after the
   daemon forgot it replaces its record (never a failure). Store: `console_store::operations`
   (table `operations`, schema v2); daemon: `consoled::hub::durable`.
5. **First run on a GUI handshake.** The default workspace, view, and surface are created,
   and the default profile's kernel is started, when the first GUI client completes its
   handshake on an empty store (Scenario A). A CLI client creates nothing. The profile
   detection runs off the hub's lock.
6. **Why a session was lost at start, from the boot time.** A live session whose host is gone
   when the daemon starts ended with a "system restart" when the system booted after the
   session started, else with "engine stopped" (spec §10.4; `console_platform::boot`).
   Two cases are reported as "engine stopped" although the machine or the logon ended: a
   Windows shutdown with Fast Startup (the kernel hibernates, so the boot time does not move),
   and a logoff without a reboot (the hosts end with the logon session). Telling those apart
   needs the logon time (no platform adapter yet). Only the notice text is affected: the
   session is lost either way.

## Consequences

- Subscribers can see a change that a crash then loses. They always learn this through the
  new instance ID, never through a wrong sequence number.
- A reply can never report a change that is not durable. A store failure stops the daemon
  (`store_failed`), and the effects queued behind the failed commit are dropped.
- A repeated operation sent to the next daemon after a crash gets the original answer when
  its change was committed, and is carried out when it was not (nothing of it is durable).
  `console-client` does not repeat an operation on a new instance today; the record is for
  clients that do.
