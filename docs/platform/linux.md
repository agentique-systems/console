# Linux: the daemon's lifetime, systemd, logout, and the session environment

How Console's processes live on Linux (spec §6.7, §6.8, §6.9, §13.6). Code:
`crates/console-platform/src/spawn/unix.rs` (detached start), `crates/console-platform/src/procenv/`
(the environment of a new kernel session).

## Where the daemon and the session hosts run

The GUI or the CLI starts the daemon when none runs, and the daemon starts one session host per
kernel session, both through `console_platform::spawn::spawn_detached`:

1. The process leads a session of its own (`setsid`): no controlling terminal, no `SIGHUP` when
   the launcher's terminal closes. Standard input is `/dev/null`, standard output and error go
   to its log file.
2. When this user has a systemd user manager (its socket `$XDG_RUNTIME_DIR/systemd/private`
   exists), the process is started through `systemd-run --user --scope --collect
   --unit=console-detached-<launcher pid>-<n>-<random>.scope`, so it lands in a transient
   **scope** of its own, outside the unit of whoever started it. In the scope a shell creates a
   start marker next to the log file and replaces itself with the program (same process ID);
   `systemd-run --scope` runs it only once the scope exists. The marker tells "the program ran
   in its scope and ended" from "`systemd-run` failed before it ran the program", so a program
   is never started twice (`a_program_that_fails_at_once_in_its_scope_is_started_once`).

**Why a scope and not a transient service.** A scope changes nothing but the control group: the
process is still started by Console, with Console's environment and standard streams;
`systemd-run` replaces itself with the program, so its process ID is known at once; nothing is
killed when its main process exits. A transient service would be started by the user manager:
with the manager's environment instead of the one Console computed, with the journal as its
output unless told otherwise, and with its process ID known only by asking the manager.

**What it buys.** Desktop environments start each application in a unit of its own (GNOME and
KDE: an `app-…scope` or `app-…service` under the user manager's `app.slice`) and stop that unit
when the application is closed, killing every process in it. The daemon and the session hosts
are not in the GUI's unit, so closing the GUI, or the desktop stopping its unit, leaves them
running (spec §6.8 survival table: "GUI exit or crash: kernel sessions keep running"). Each
session host has a scope of its own too, so a daemon that exits (an upgrade, a crash) leaves its
hosts running. Tested on a builder with a user manager (`remote run --user-manager`):
`crates/console-platform/tests/spawn.rs`,
`the_daemon_gets_a_unit_of_its_own_and_outlives_the_launchers_unit` (runs
20261123-032912-bb7c and 20261123-035034-13c3: the daemon in `console-detached-…scope`, alive
after `systemctl --user stop` of the launcher's unit). The same builders show that a launcher
outside the user manager's control groups (the test process itself, started through SSM) also
gets `SystemdRun`.

**A launcher outside the user manager.** An SSH login's processes are in the session's scope,
which the system manager owns; a system service's (SSM's agent) are in its service. Such a
launcher still gets `SystemdRun`: the user manager has the system manager move the process,
which systemd allows for the user's own processes (seen on the builders, above). An SSH login is
not a fallback case.

**Fallback.** Without systemd, without a user manager for this user (a session logind does not
know, a container, a minimal system), or when `systemd-run` fails before it runs the program,
the process runs in its own session only, started once. The launcher's log says so at info
level ("no systemd user manager for this user: the process runs in its own session only
(setsid), without a unit of its own") or, when `systemd-run` failed, at warning level. Tested in
`without_a_user_manager_the_daemon_runs_in_its_own_session_and_the_log_says_so`.

## Logout (spec §6.9)

"Logging out may end the daemon and all hosts depending on OS policy. Console documents this and
does not work around it." On Linux the policy is systemd-logind's and the user manager's:

| Setting | At logout |
|---|---|
| `KillUserProcesses=yes` in `logind.conf` | logind stops the session's scope at once: everything started in the login session ends. Console's scopes are not in the session's scope, but they are units of the user manager, which stops with the user's last session (below). |
| `KillUserProcesses=no` (the default on Ubuntu, Debian, Fedora) | the session's processes are left running. The user manager (`user@UID.service`) still stops when the user's last session ends, after `UserStopDelaySec` (10 s by default), and every unit of it stops with it: **Console's daemon and session hosts end at logout** whenever they run in their scopes. |
| `loginctl enable-linger <user>` | the user manager runs from boot to shutdown, independent of sessions: Console's daemon and kernel sessions survive logout. |
| no systemd user manager (the fallback above) | only the process's own session protects it: with `KillUserProcesses=no` it survives logout; with `yes` it may still be killed, because logind kills by the control group the process was started in. |

So, as spec §6.8's survival table says ("Reboot or logout: all kernel sessions end"), a user
should expect kernel sessions to end at logout. Notebooks and history are unaffected: they are
restored at the next start (§10.4). A user who wants kernels to outlive logout enables lingering
for their account (`loginctl enable-linger`); Console never changes logind's settings or
lingering itself.

## The environment of a new kernel session (spec §6.7)

"Linux: the session/systemd user environment; optionally captured from a login shell (setting)."
At every kernel start the session host computes the environment in this order, each step over
the one before:

1. **The session's environment**: what the daemon was started with (the desktop session's,
   through the GUI that started it).
2. **The systemd user manager's environment, as of now** (`systemctl --user show-environment`,
   at most 2 s, then the step is skipped and logged): a variable the manager holds wins. What the
   desktop session imported into the manager (`dbus-update-activation-environment --systemd`,
   `systemctl --user import-environment`), `environment.d` files, and `systemctl --user
   set-environment` reach the next kernel without restarting the daemon, as the registry does on
   Windows. A variable the manager does not hold stays as the session gave it.
3. **Optionally, a login shell** (`LoginEnvOptions::capture_login_shell`, a setting): the user's
   shell, started as a login shell with the environment of steps 1 and 2, prints its
   environment, which replaces it (its profile's changes on top).
4. Console's own variables (`TERM`, `COLORTERM`, `TERM_PROGRAM`, `TERM_PROGRAM_VERSION`,
   `CONSOLE_KERNEL_SESSION_ID`, `CONSOLE_CHANNEL` (the release channel of the session's daemon,
   which `console` uses when `--channel` is not given), the session's CROP variables), with
   Console's internal ones and inherited CROP variables removed.
5. The profile's overrides (`LaunchSpec.env_overrides`).

Tested on a builder with a user manager: a variable set with `systemctl --user set-environment`
after the test started reaches a new kernel and the programs it starts
(`apps/console-host/tests/full.rs`,
`a_variable_set_in_the_user_manager_reaches_a_new_kernel`), byte for byte through the quoting of
`show-environment` (`crates/console-platform/tests/procenv_unix.rs`).

Known limits:

- A variable removed from the user manager after the daemon started stays in new kernels if the
  session gave it to the daemon (step 1 keeps it).
- The user manager's values win over the session's. A daemon started over SSH on a machine where
  the same user also has a desktop session gets the desktop's values for what the desktop
  imported into the manager: its kernels see the desktop's `DISPLAY`, `WAYLAND_DISPLAY` and
  `SSH_AUTH_SOCK` (the desktop's agent), not the SSH session's (a forwarded agent, X11
  forwarding). Set them in the profile's overrides (step 5) where that matters.
