# `cargo xtask remote`: the EC2 build farm (operator guide)

Builds, tests, and benchmarks run on disposable AWS EC2 instances ("builders") instead of the
developer's PC. Everything is one Rust command (spec §13.5); the code is in `xtask/src/remote/`.

## Prerequisites

- AWS CLI v2. It is found on `PATH`, then at `CONSOLE_AWS_CLI`, then in the standard install
  locations (`%LOCALAPPDATA%\Programs\Amazon\AWSCLIV2\aws.exe`, `%ProgramFiles%\Amazon\AWSCLIV2`).
- A logged-in profile. The tool never logs in; when the SSO session has expired it stops and
  prints `aws sso login --profile <profile>`.
- Profile and region: `--profile`/`--region`, else `AWS_PROFILE`/`AWS_REGION`, else
  `.console-dev/remote.toml` in the **main** checkout (shared by every worktree; git-ignored):

  ```toml
  profile = "<profile name>"
  region = "<region>"
  # budget = "console-build-farm"   # optional; the budget the launch guard reads
  # max_builders = 6                # optional; the most builders running at once (1 to 64)
  ```

- A budget named `console-build-farm` (or the configured name) filtered on the cost allocation
  tag `Project=console`. Launches are refused at 80 % of its limit; there is no override.
- Once per account and region: `cargo xtask remote setup`, then one image per OS you use,
  from a clean checkout (the image's libraries are built from its `HEAD`):
  `cargo xtask remote ami build --os linux-arm64` (about 25 minutes),
  `--os windows` (about 60 minutes, much of it the snapshot), and for `remote run --wsl`
  `--os windows --wsl` (the `windows-wsl` image; a little longer: one restart). Rebake after a change to the
  pins (`xtask/src/remote/pins.rs`, `crates/console-pty/src/pin.rs`,
  `crates/console-terminal/vt_pin.rs`) or the toolchain; a rebake after large `Cargo.lock`
  changes keeps the dependency cache current (runs fetch only what it lacks).

Run the tool from the checkout whose `HEAD` you want to build. While the build-slot bootstrap
rule is in force, build xtask once with `pwsh scripts/cargo-slot.ps1 build -p xtask` and run a
copy of the binary, so a long remote run neither holds the local build slot nor locks the
shared `xtask.exe`.

## Commands

| Command | Does |
|---|---|
| `remote setup` | Creates or verifies the bucket, the IAM role, instance profile, and agent policy, the security group, the log group (and the region's default VPC if it has none). A second run prints `setup: nothing changed`. |
| `remote run --os <linux-arm64\|linux-x64\|windows> [--gpui] [--desktop [--sway] [--gpu]] [--user-manager] [--wsl [--bare-metal]] [--timeout <min>] [--wp <id>] [--as-system] [--allow-dirty] [--exclusive [--instance-type <type>]] [--scratch-volume <GiB>] [--direct-nextest [--prepare "<cargo args>"]] -- <cargo args>` | Sends `HEAD` as a git bundle, runs `cargo <args>` on a builder in a fresh clone as the builder's standard user, streams the output, downloads results to `target/remote/<run>/` (`log.txt`, `cargo.log` on Linux, `job.log` on Windows, `nextest/<profile>/junit.xml`, `criterion/**/*.json`, `sccache.txt`, `exit-code`, `summary.txt`; with `--desktop` also `screenshots/*.png`), and exits with cargo's true status. With `--direct-nextest` it runs `cargo-nextest <args>` instead (see below); with `--desktop` it runs in a desktop: the standard user's session on a Windows desktop builder, or an X server in memory (`--sway`: a headless sway) on Linux (see "Desktop builders"); `--user-manager` gives the Linux build user a systemd user manager; `--wsl` runs on a Windows builder with WSL2 (see "WSL builders"); `--gpu` runs a Windows desktop run on an NVIDIA GPU (see "GPU builders"). |
| `remote fresh [--wp <id>] [--from <step>] [--until <step>] [--keep] [--instance <id>]` | The M0 fresh-machine check: the README's steps on a new Windows Server from the base image (see "Fresh machine"). Exits with the first failing step's status. |
| `remote try [--wp <id>] [--timeout <min>]` | A trial build for the developer's PC: a Windows release build of `console`, `console-gui`, `consoled`, and `console-host` from `HEAD` on a builder of its own, without the compiler cache, packaged and downloaded to `%LOCALAPPDATA%\console-dev\try\<run>\` with every file checked against the list SSM reports from that builder (see "Trial builds"). Runs nothing locally; exits with the build's status. |
| `remote launch --os <os> [--lifetime <min>] [--wait]` | Starts an idle builder: pre-warm a Windows builder before a session, or test the self-destruct with a short lifetime (10 to 180 minutes). |
| `remote status` | Every live resource tagged `Project=console`: instances (with their kind: the OS, `+desktop` for a desktop builder, and `+nested`, `+metal`, or `+gpu` for their hardware, as in `windows+desktop+gpu`; their cost per hour, spot or on demand; and the runs holding them, or `unknown` when the leases cannot be read), volumes, spot requests, images (one current per OS and kind: `windows`, `windows-wsl`) and snapshots, bucket size, log group size, and the free infrastructure (default VPC, security group, IAM role with its policies, instance profile, agent policy); estimated cost; and the line `summary: running instances: N, unattached volumes: N, open spot requests: N`. |
| `remote sweep [--dry-run] [--all]` | Terminates idle builders (a builder whose leases cannot be read counts as busy); with `--all` (the kill switch) every builder, without reading anything from S3. Then cancels open spot requests, deletes unattached volumes, images older than the current one per OS with their snapshots (except an image a live builder runs from), and orphan snapshots, and verifies and prints the three counts. Fails if anything billable is left. |
| `remote ami build\|list\|prune --os <os> [--wsl]` | Bakes an image from the checkout's `HEAD` (pinned tools and libraries, see below; refused with uncommitted changes), lists images, deregisters older images and deletes their snapshots, except an image a live builder (another agent's, say) still runs from, which a later `prune` or `sweep` removes. `build` ends with `prune`: one current image per OS and kind replaces the previous one. `build --os windows --wsl` bakes the `windows-wsl` image (see "WSL builders"). A bake's ID, and the name of its image (`console-<os>[-wsl]-<bake ID>`), is the time plus a random part, so two bakes started in the same second do not collide. |
| `remote prices [--os <os>] [--gpui] [--hardware <standard\|nested\|metal\|gpu>]` | The candidate table (spot price per vCPU-hour, memory floor) and the choice per OS, for standard builders or the given hardware. |
| `remote cost` | Month-to-date spend of the budget and its share of the limit. |

Examples:

```
cargo xtask remote run --os linux-arm64 -- nextest run -p console-domain
cargo xtask remote run --os linux-arm64 -- check --workspace --target x86_64-unknown-linux-gnu
cargo xtask remote run --os linux-arm64 -- clippy -p console-ui --all-targets -- -D warnings
cargo xtask remote run --os windows -- nextest run -p console-domain
cargo xtask remote run --os windows -- nextest run -p console-pty
cargo xtask remote run --os windows -- nextest run -p console-terminal
cargo xtask remote run --os windows --gpui -- build -p console-gui
cargo xtask remote run --os windows --direct-nextest -- nextest run -p console-host
cargo xtask remote run --os windows --desktop -- run -p console-ui --example grid_demo -- --mode idle --seconds 30
cargo xtask remote run --os linux-arm64 --desktop -- test -p console-gui --test linux_smoke -- --nocapture
cargo xtask remote run --os linux-arm64 --desktop --sway -- test -p console-gui --test linux_smoke -- --nocapture
cargo xtask remote run --os linux-arm64 --user-manager -- nextest run -p console-platform
cargo xtask remote run --os windows --wsl -- nextest run -p console-wsl
cargo xtask remote run --os windows --desktop --gpu -- test -p console-gui --test linux_smoke -- --nocapture
```

**What every run finds.** The images carry the pinned libraries that `cargo xtask conpty` and
`cargo xtask vt` build, in a developer cache that every job names with `CONSOLE_DEV_CACHE`
(`C:\console-dev`, `/opt/console-dev`): the tests and `console-terminal`'s build script find them
through the same lookup as on a developer's PC, and no run builds libghostty-vt (every build
of `console-terminal` links it: from the image's cache on a builder, from what `cargo xtask vt`
built on a developer's PC; `--prepare "xtask vt"` is not needed on a builder: it finds the
library built and builds nothing).
The cache belongs to root/SYSTEM and is read-only for the build user, so `cargo xtask vt` for a
target the image does not carry fails on a builder. Windows jobs set
`CONSOLE_REQUIRE_PINNED_CONPTY=1`: the image has the pinned pair, so a pinned-ConPTY test that
would skip fails instead. The images also carry the dependency cache of the baked commit
(`cargo fetch --locked`, including the GPUI git sources), so a run downloads only what changed
since.

**`--direct-nextest`.** On Windows `cargo` puts itself and everything it starts into a job
object with `KILL_ON_JOB_CLOSE` and without breakaway, so a test run through `cargo nextest`
cannot start a process detached the way Console does (spec §6.3, §6.8: `spawn_detached` refuses
with `BreakawayRefused`). With `--direct-nextest` the job runs `cargo-nextest` itself (Windows:
`cargo-nextest.exe nextest run …`; Linux the same, for parity); `cargo-nextest` still builds
through `cargo`, but the test processes are its children, in its per-test job that allows
breakaway. The job also sets `CONSOLE_REQUIRE_DETACHMENT=1`, so a detachment test that would
skip fails instead (callers no longer pass it). The arguments after `--` are `cargo-nextest`'s
and start with `nextest`. `--prepare` runs one `cargo` command first in the same job (one
string, split at whitespace, quoted like the other arguments); a failure ends the run with its
status. The timeout bounds both commands together. The same holds for `xtask ci`, which runs
inside `cargo xtask`: `xtask ci --gui` builds the daemon and the session host beside `console`,
so the GUI crates' end-to-end tests (`apps/console/tests/show.rs`) run for real on Linux, but on
Windows they print `SKIP` (the daemon cannot start its hosts detached inside cargo's job; run
20261123-000149-626d) and run for real only with `--direct-nextest`.

**`--scratch-volume <GiB>`.** A builder's root volume is restored lazily from its image (see
"Hydration at boot"): the first access of each block waits for it, so a run that writes much on
a new builder can meet writes that take hundreds of milliseconds (M-08's flood saw chunk-file
flushes of 150–900 ms that way, and its rate fell from about 40 to 4 MB/s). This option
attaches a new, empty gp3 volume of that size (1 to 200 GiB) at launch: created without a
snapshot, it has gp3's baseline performance (3,000 IOPS, 125 MiB/s) from its first block. Before
the command, root (Linux) or SYSTEM (Windows) finds it — the one disk of exactly that size that is
not the boot disk and holds no partition or file system — formats it (ext4 with its inode
tables written at once, so no background initialisation runs during the command; NTFS on
Windows), mounts it (`/mnt/console-scratch`, or drive `S:`), and makes the run's directory on it
(`/mnt/console-scratch/<run>`, `S:\<run>`), given to the user while it is empty, as the run's
own directory is. The command finds that directory in `CONSOLE_SCRATCH_DIR`; the job log has a
line `== scratch volume: <disk>, <GiB> GiB, …`. The volume needs a builder of the run's own
(every Linux run; `--exclusive` on Windows) and is deleted with it (`DeleteOnTermination`). It
carries the tags of every launch (`Project=console`, …), so the budget counts it, `remote
status` lists it with its instance (`attached=<instance> (deleted with it)`, its hourly cost in
the estimate), and `remote sweep` would delete it if it were ever left unattached. A 20 GiB
volume costs about $0.002 an hour. Fast snapshot restore of the image would also avoid the lazy
restore, but costs per hour and per zone whether runs use it or not, so it is not used.
`cargo xtask bench --metric M-08` passes `--scratch-volume 20`, and the flood test keeps its
stores there.

## How it works

- **No inbound access.** No SSH, no key pairs, no inbound security-group rules, no Elastic IPs,
  NAT gateways, load balancers, or VPC endpoints. Commands go through SSM Run Command; their
  output goes to the CloudWatch log group `/console/remote` (7-day retention) and is streamed
  from there. Code goes in and results come out through the bucket. IMDSv2 is required.
- **Volumes.** Every builder has a gp3 root volume from its image, deleted on termination; a
  `--scratch-volume` run's builder also has an empty data volume, deleted on termination too.
  Both carry the launch's tags.
- **Builders destroy themselves.** Shutdown behaviour `terminate`, and a guard installed by the
  user data that survives reboots (an enabled systemd timer on Linux; a SYSTEM scheduled task
  with a startup trigger and an unlimited one-minute repetition on Windows). Every minute it
  powers the builder off when its deadline has passed: the `ExpiresAt` tag (read from instance
  metadata: an absolute deadline set at launch, default 3 hours), but never later than 3 hours
  after boot, because the tag comes from the launching PC's clock. It also powers off after 20
  minutes without a running command. A running-command marker older than 165 minutes (the
  longest timeout plus margin) was left by a killed job and is ignored. A command stops at its
  timeout (Linux: `timeout`; Windows: the task's time limit); SSM's own limit is 5 minutes
  longer, so the job's cleanup always runs. Jobs report exit statuses 194 (Linux) and 3010
  (Windows) to SSM as 1, because SSM would reboot the builder; the true status travels in
  `exit-code`. As a backstop in case the guard cannot run, the system's own shutdown timer is
  set for the same deadline: by the Linux user data (`shutdown -P +<minutes>`), and on Windows
  by the user data and the guard at every start (`shutdown /s /t <seconds>`; the guard cancels
  it before a shutdown of its own, since Windows refuses a second pending one).
- **Sharing.** Linux builders, image bakes, and the builders of `--as-system`, bare-metal, and
  GPU runs serve one run and are terminated after it (`ConsoleReuse=no`). Windows builders are reused, one run at a
  time (`ConsoleReuse=serial`): a run takes the lease of an idle warm builder that runs the
  current image and has enough memory and lifetime left (`leases/<instance>/0` in the bucket,
  S3 conditional writes), or launches a new one. Older versions of the tool shared builders
  tagged `yes` between two runs at once; this version never takes one of those, and they never
  take a `serial` builder. At most `max_builders` (default 6) builders exist at once (pending,
  running, stopping, or stopped); a launch beyond that is refused. Launches are serialised
  through a lease in the bucket (`leases/launch-lock/0`), held from
  the count until the new instance shows in it, so two launches cannot both pass the limit; a
  lock left by a crashed process frees itself after 10 minutes (a launch waits up to 3).
  Because a slow launch can still hold a lock that has expired, every launch counts again once
  its instance shows: above the limit, it terminates its own instance and fails (of two
  overlapping launches, the one that counts last sees both). Desktop builders take only
  `--desktop` runs, one at a time, and no other run takes them.
- **When the limit is reached.** A run that can use a warm builder (an idle Windows builder of
  its kind) takes it and is not affected. A run that needs a new builder does not
  wait for one: it fails at once with `N Console builders are already running (the limit is
  N …)` and a non-zero exit status, after uploading its bundle and before anything is launched;
  run it again later (idle builders power off 20 minutes after their last command, and
  `remote status` shows which are idle). The only wait is for the launch lock while another
  launch holds it: up to 3 minutes, then the run fails.
- **Spot first.** The cheapest spot price per vCPU that meets the memory floor (Linux: 2 GiB per
  vCPU; Windows: 16 GiB, 32 GiB with `--gpui` or `--desktop`); up to six spot offers (cheapest first, one per
  type and zone, so usually the two cheapest types in every zone), then on-demand. Never GPU,
  bare metal, Mac hosts, or more than 64 vCPUs, except where a run asks for them explicitly
  (`--gpu`, `--wsl --bare-metal`; see "WSL builders" and "GPU builders"). A run whose builder disappears (spot
  interruption) is retried once on a new instance. The shutdown of a reclaimed builder ends the
  build first (on Windows the task ends with result 0x00041306, "the job stopped without an exit
  code"), and SSM may deliver that failure before the instance is gone; the job therefore reads
  the interruption notice from instance metadata and prints `== builder lost: spot interruption`,
  and `remote run` then retires the builder and retries the same way. A bake launches on demand only (same type
  choice): it runs for up to an hour, and a spot interruption would lose all of it, which
  happened to two Windows bakes in one morning. On demand costs about twice the spot price,
  roughly $0.35 more per Windows bake.
- **Losing AWS.** Following a run survives transient AWS errors. After 5 minutes without one
  successful AWS call the run cancels its command and stops; its lease is not given back but
  expires by itself, because the command may still be running. An expired SSO session stops
  everything at once.
- **Standard user.** SSM runs scripts as root or SYSTEM; the cargo command does not. Linux runs it
  as `runner` (no sudo rights) through `sudo -u runner -H`; Windows runs it as the local standard
  user `console-runner` (member of `Users` only, granted "Log on as a batch job") through a
  scheduled task with run level `Limited`: an ordinary Medium-integrity batch logon with its own
  profile (`C:\Users\console-runner`). For each run the job generates a random password on the
  builder, sets it, registers the task with it, starts it, and unregisters the task (and so its
  stored password) when the run ends; the password exists only in that process and in Task
  Scheduler's credential store. (Password-less S4U tasks are refused with "Access is denied"
  when SYSTEM registers them for another user.) The task runs `powershell.exe -NoProfile`, and
  cargo, cargo-nextest, git, and sccache by their full paths. A `--desktop` run instead
  registers an interactive task (logon type
  `Interactive`, run level `Limited`), which runs in the user's logged-on desktop session with
  that session's token and stores no password. Every run log starts with the identity (`id`,
  `whoami /user /groups`). `--as-system` runs as root/SYSTEM on an exclusive builder and is for
  image or setup steps only.
- **Arguments.** Cargo arguments reach the builder as single-quoted words of a bash array or a
  PowerShell array and are never evaluated as code. On Windows an argument may not contain a
  double quote; no argument may contain a line break.
- **Run directories.** Each run gets a new directory named after the run (Linux
  `/var/console/runs/<run>`, Windows `C:\r\<run>`), which root/SYSTEM makes under a parent of
  its own and gives to the user while it is still empty (owner, and on Windows Modify; git
  refuses a repository the user does not own). Root and SYSTEM never delete, re-permission,
  take ownership of, or walk a run's directory, or anything else the user can write. A Linux
  builder serves one run, so its directory ends with the instance. On a Windows builder the
  user's own task deletes the earlier runs' directories as its first step (`rmdir /s /q` on
  names of runs only; what it cannot delete stays, with a note in the log). SYSTEM frees no
  space: when less than 30 GiB is free after a run, the job prints `== builder full:` and
  `remote run` tags the builder `ConsoleReuse=no`, so no later run takes it; it powers itself
  off after 20 idle minutes, or `remote sweep` ends it.
- **Files root and SYSTEM read.** The run's results (JUnit, benchmark JSON, screenshots) are
  collected and uploaded by the user's own process, with `--no-follow-symlinks`. Linux root
  uploads only its own output directory (`/var/console/out-<run>`: log, status, cache
  statistics), which the user cannot write. Windows SYSTEM reads exactly two files of a run,
  `job.log` and `exit-code` (a trial build adds a third, its package list; see "Trial
  builds"): it creates them in a directory of its own
  (`C:\console\runs\<run>`, where the user can create nothing) before the user has any access,
  with permissions that let `console-runner` read and write them but not delete, rename,
  re-permission, or own them, and reads them only through handles it opened then and keeps
  open without delete sharing, so a swapped name, hard link, or reparse point cannot redirect a
  read. The user's task uploads those two files to the bucket itself at its end; SYSTEM then
  closes its handles and deletes the files and their directory (it keeps a trial's list, as
  read through its handle, in `C:\console\kept\<run>`, which only SYSTEM may write).
- **Programs and configuration root, SYSTEM, and later runs use.** Nothing root or SYSTEM runs
  or finds by name is the user's. Root's part of a Linux job and the guard use a fixed system
  PATH (`/opt/cargo/bin` is only in the build's PATH). The SYSTEM part of a Windows job, the
  guard, and the bake call every program by its full path under a fixed system `Path`, and
  `C:\rust\cargo\bin` is never on the machine Path. `C:\console` (guard, task scripts,
  markers, run files), `C:\r`, and the developer cache `C:\console-dev` have no inherited
  permissions (SYSTEM and Administrators full control, Users read and execute). `rustup`,
  `cargo/bin`, and the cargo configuration in `CARGO_HOME` (`config.toml`, empty on Windows,
  and `config`, a hard link to it, so that the user can create neither name; cargo sees one
  file and does not warn) belong to root/SYSTEM and are read-only for the user, as is
  `C:\.cargo` (where cargo would look for a configuration above `C:\r\<run>`, and a user could
  otherwise create one); the user may add entries to `CARGO_HOME` (cargo's caches and lock
  files) but not replace or delete what is there (Linux: the directory is the runner group's
  and sticky; Windows: the user has no right to delete what it did not make). On Windows the
  job's PowerShell runs with `-NoProfile`, its first statement limits the module path to PowerShell's own modules (`$PSHOME\Modules`), and the
  script then replaces its whole environment with one SYSTEM makes for the run (the machine's
  variables, the system folders, and the user's profile path); git reads an empty global
  configuration of SYSTEM's.
- **Checks in each bake.** The bake fails if any directory on root's PATH, `/var/console`,
  `/var/console/active`, `/opt/rustup`, or `/opt/cargo/bin`, or on the Windows machine Path,
  `C:\console`, `C:\console\tasks`, `C:\console\active`, `C:\console\runs`, `C:\r`, or
  `C:\rust`, is owned or writable by the runner or a group in its token (an owner can always
  change the permissions), and if any entry of the developer cache, of the toolchain
  (`rustup`, `cargo/bin`), of the cargo configuration files, or (Windows) of `C:\.cargo` is:
  every entry, recursively, without entering links, and a link counts as unsafe. Positive
  controls show that the checks see a writable and a runner-owned directory. A task run as
  `console-runner` then tries to break the rest, and the bake fails if one attempt works: to
  delete, rename, and re-permission a run file and to append to it (which must work); to
  re-permission the run files' directory and create a file in it; to rename, write, and add to
  the toolchain and the cargo configuration. It also logs what a logon of the user gets.
- **Hygiene between runs.** Before and after each run the user's processes are killed and its
  crontab (Linux) or its scheduled tasks (Windows) removed, round after round (at most 30)
  until a round leaves neither; a desktop builder's user is also logged off (below). Each bake
  fails if the image would hold a process, a scheduled task, or a crontab of the user. This keeps one run's leftovers,
  such as its `sccache` server or a stray test process, out of the next run. It is best effort
  and not a security boundary: what remains is noted in the log, and the protections above do
  not depend on it.
- **Caching.** `sccache` with the bucket's `cache/<os>/` prefix. Dependencies keep their paths
  (in `CARGO_HOME`) from run to run; each run's directory has a new path, so cache entries
  whose keys contain the workspace's path do not hit.
- **Hydration at boot (Windows).** A builder's volume is restored from its image lazily: the
  first read of each block is a network fetch, which made the first start of PowerShell 7 on a
  new builder take 10 to 12 s (34 s for an interactive Windows PowerShell, M0-25). The image
  has a SYSTEM task, `console-hydrate`, that runs at every boot at below-normal priority and
  reads, once and in the background, six trees at a time, in this order: what a shell starts
  first (Windows PowerShell, its engine assembly in the GAC, PSReadLine, PowerShell 7), the
  Rust toolchain (`C:\rust\rustup`, `C:\rust\cargo\bin`), Git (with Git Bash), Neovim,
  Python, and last the rest of `Program Files\WindowsPowerShell` (689 MiB in 4,019 files, the
  largest tree). On a new builder PSReadLine was read 105 s after boot, PowerShell 7 377 s,
  the toolchain 306 s, and the first start of PowerShell 7 took 2.0 to 2.6 s; the volume gives
  a few MiB/s, so the rest takes longer (Git was not done 660 s after boot). It only reads (it
  writes nothing but its log), follows no link, and reads only trees the bake checked, entry
  by entry, that `console-runner` cannot write (one it could is left out, with a note in the
  bake log; not the cargo caches, which the user writes). No run waits for it; its log is
  `C:\console\hydrate.log` (per tree: files, MiB, seconds, and when it finished after boot),
  which runs may read.
- **Hydration at boot (Linux).** The same lazy restore made the first start of PowerShell 7 on a
  new Linux builder slower than the kernel tests' start-up windows. The Linux image has a root
  service, `console-hydrate.service` (lowest CPU and I/O priority, at every boot), that reads
  PowerShell's tree (`/opt/microsoft/powershell/7`, which the bake checks `runner` cannot write)
  once in the background, regular files only, following no link; its log is
  `/var/console/hydrate.log`. No run waits for it. The bake also starts PowerShell once as
  `runner` and as root, so that its per-user first-start files are in the image.
- **JUnit.** If the checkout's `.config/nextest.toml` has no `junit` setting, the job adds
  `[profile.default.junit]` and `[profile.ci.junit]` with `path = "junit.xml"` to the throwaway
  clone (not to the repository).

### Threat model

Builders are disposable and run this project's checkouts, sent by its developers and agents,
and with them the build scripts and tests of hundreds of third-party crates (any of which a
compromised release could turn against the farm). Within that, the farm protects:

- **No escalation.** A run cannot gain root or SYSTEM rights: root and SYSTEM run nothing the
  user can write, read only the files described above and only in the way described, and never
  delete, re-permission, take ownership of, or walk what the user can write.
- **The cost limits.** A run cannot defeat the guard, its deadline, or the shutdown backstop:
  they are root's and SYSTEM's (a systemd timer or a SYSTEM task, scripts the user cannot
  write, the system's own shutdown timer), and the user has no right to stop them.
- **The cloud account.** The instance role gives a run nothing beyond the two policies under
  [Builder permissions](#builder-permissions): it can read bundles and the compiler cache,
  write results and the compiler cache, and report to SSM and CloudWatch.
- **Trial builds against every other run.** A trial package reaches a developer's PC, so
  nothing of its integrity comes from what every builder's role may write (the bucket's
  `results/`, which per-run scoping would close and which stays deferred, and the log group,
  where any builder may put events in any stream). The list of the package's files with their
  SHA-256 and the commit, and the build's exit code, come from SSM's own report
  (`get-command-invocation`) of commands on the trial's builder; the client downloads only the
  files on that list, each only if it is still the object it listed, and refuses any
  difference (see "Trial builds"). The build runs on a builder launched for it, from the
  commit's source and the image alone (no `sccache`, a new target directory), so nothing
  another run put in the shared compiler cache or left on a reused builder goes into it.
  This rests on two assumptions. First, AWS ties the agent's `ec2messages` and `ssmmessages`
  calls (fetching a command, `SendReply` with its output and status) to the calling instance's
  own credentials, so no builder can report output for another instance's command: every
  builder's role holds those actions on `"*"` (they support no resource scoping), and the
  instance identity of the credentials is what keeps one builder from answering for another.
  Second, the trial builder is never reused: it is launched for the trial with
  `ConsoleReuse=no` (no later run takes it) and terminated after it, so the only code that ever
  ran on it as `console-runner` is the trial's own (`trial_launch`, tested).

- **Nested virtualization and WSL (`--wsl`).** A WSL builder's hypervisor is Hyper-V inside the
  EC2 instance (AWS's Nitro hypervisor below it isolates the instance, as for every builder;
  enabling nested virtualization is a launch option of the instance, not a grant to the guest).
  The WSL VM runs under the WSL service (SYSTEM) on behalf of `console-runner`: what runs in the
  distribution has `console-runner`'s rights on Windows (through `/mnt/c` and interop), no more.
  Root inside the distribution is `console-runner`'s to take (`wsl -u root`), as on any PC: the
  distribution is the user's, not a boundary. The distribution is imported by the user's own
  task from the image's pinned root file system, which the user cannot change (the developer
  cache); SYSTEM never starts WSL. With nested virtualization on, Windows turns Credential Guard
  and VSM off; no builder holds a credential they would protect (no domain, and the only stored
  password is the desktop builder's auto-logon secret, which LSA keeps as before).
- **GPU drivers' source.** A GPU builder installs NVIDIA's GRID driver from AWS's driver bucket
  for EC2 (`ec2-windows-nvidia-drivers`), pinned by its S3 object version (which never changes)
  and its SHA-256 in `pins.rs`, like every other download of the farm. The builders' role
  cannot read that bucket; the run's client copies that exact version (only while it has the
  pinned ETag) into the farm's bucket under `bundles/`, which builders may read but not write,
  and uses the copy only when S3's SHA-256 of it is the pinned one; the builder's user data
  checks the SHA-256 again and that the file is validly signed by NVIDIA (Authenticode) before
  SYSTEM installs it, before any run's code is on the builder.
- **The cost limits of costly hardware.** Bare-metal and GPU builders are launched only when a
  run asks for them, serve that run alone, are terminated after it, and live only its timeout
  plus 50 minutes. Bare-metal launches are capped at 240 and GPU launches at 180 minutes of
  builder lifetime per UTC day (`leases/<hardware>-<date>/`), recorded under the launch lock;
  the budget guard and the builder limit apply as always. A launch line names the price it
  pays: the spot price, or on demand the Price List's.

It does not protect:

- **A trial build against its own builder.** The commit's own code and its dependencies'
  build scripts run on the trial builder as `console-runner`, which writes the package and the
  list: what they do there they could do on the developer's PC building the same commit, so a
  trial build is as trustworthy as building that commit locally with the image's toolchain,
  dependency sources, and pinned libraries, and no more. The ConPTY pair and the Visual C++
  runtime are checked against their pins on the PC as well.

- **A run's own results.** Code under test runs as the user that writes the run's log, exit
  code, JUnit, and screenshots, so it can falsify them. The exit status `remote run` reports
  comes from the `exit-code` file the run's own job uploads to `results/`, which every
  builder's role may write; scoping the bucket per run is deferred (with the cache scoping
  below).
- **Later runs on a reused Windows builder.** A run can leave state in the reused account that
  affects later runs on the same builder: its saved and volatile environment
  (`HKCU\Environment`, `HKCU\Volatile Environment`; Windows builds every logon's environment
  from them, so a value there, `COR_PROFILER` for example, reaches the job's PowerShell before
  its script replaces the environment), the rest of its registry and profile, Run keys and
  Startup items (run at a desktop builder's next logon), per-user COM registrations, the profile's other settings and its
  `sccache` directory, and the sources cargo extracted into its registry and git caches. On a WSL
  builder, its WSL settings (`%USERPROFILE%\.wslconfig`, `.wslgconfig`, which shape the user's
  next VM; each `--wsl` run deletes both and stops the VM before it unregisters the earlier
  distributions) and anything it stored in the earlier run's distribution until that is
  unregistered. It can also write the shared `sccache` cache in the bucket, which every builder
  writes with the same role. This is the same class as the S3 cache scoping that is deferred. It is accepted for
  disposable builders that run Console's own code; the measures above keep runs from
  disturbing one another by accident and keep root, SYSTEM, the image, the toolchain, and the
  account out of a run's reach.

### Desktop builders (Windows, `--desktop`)

GUI tests (Spike I: input methods, AltGr, UI Automation; the fresh-machine check) need a real
interactive desktop. A desktop builder is a Windows builder from the same image, tagged
`ConsoleReuse=desktop` (so a tool that does not know desktop builders never takes one), whose
standard user `console-runner` is logged on to the console session by Winlogon's auto-logon:

- **Setup.** The builder's user data (after the guard) runs once: it generates a random
  password on the instance (24 bytes from the system's cryptographic generator), sets it on
  `console-runner`, stores it as the LSA secret `DefaultPassword` (`LsaStorePrivateData`, the
  documented store Winlogon reads the auto-logon password from), sets `AutoAdminLogon=1`,
  `ForceAutoLogon=1` (after a logoff Winlogon logs the user on again at once),
  `DefaultUserName=console-runner`, and `DefaultDomainName` in
  `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon` (and removes any
  `DefaultPassword` registry value), and restarts the builder once. After the restart Winlogon
  logs the user on; `remote run` waits until the user's shell runs in an interactive session
  (a probe through SSM, up to 15 minutes) before it sends the first run.
- **What is stored, where, and who can read it.** The password exists in the memory of the
  user-data script while it runs, in the account database as the account's password hash, and
  in the LSA secret `DefaultPassword`. LSA secrets live in the `SECURITY` hive, which only SYSTEM
  can open; reading one takes SYSTEM or administrator rights. `console-runner` (member of
  `Users` only) cannot read it. The password is never printed, logged, written to a file or a
  registry value, put in a script, an image, S3, or CloudWatch, or sent anywhere; it never
  leaves the instance. The only account on the builder with administrator rights is the local
  Administrator, whose password nobody knows (no key pair is used).
- **Runs.** A desktop run registers an interactive task for `console-runner` (logon type
  `Interactive`, run level `Limited`): it runs in the logged-on session at Medium integrity with
  that session's token, stores no password, and its own console window is hidden; the windows
  it opens are on the desktop. Desktop runs never set a password. Before and after each run the
  job logs the user off, which ends every process of its session; Winlogon logs it on again
  into a fresh session (up to 3 minutes are allowed), which is kept, and every older process of
  the user is killed (hygiene, as above). Everything else is as for other Windows runs (run
  directories, run files, leases, one run at a time), and only desktop runs use desktop
  builders.
- **Screenshots.** The job saves a PNG of the whole desktop every 5 seconds when the picture
  changed, at most 100, in `screenshots/` of the results (taken in the user's session; a
  failure is recorded in `screenshots/error.txt`).
- **A desktop fit for GUI tests.** The image gives `console-runner` no screen saver (it would
  lock the session), `ForegroundLockTimeout` 0 (a window may take the foreground without user
  input), and the classic console host as its console (it keeps the job's hidden console window
  hidden; a terminal it is handed to would show it); the display never turns off, there is no
  first-logon animation, and the Shutdown Event Tracker is off (it would ask the logged-on user
  in a modal dialog why the builder restarted). Its language list holds English (US) first
  (the display language), then the German, Polish (Programmers), and Swedish layouts and the
  Microsoft Japanese, Simplified Chinese (Pinyin), and Korean IMEs, which are part of Windows
  Server 2025 (the bake checks that each is registered; nothing is downloaded for them; the
  language features from Windows Update took 11 to 14 minutes each and are not installed). The
  display is EC2's basic display adapter (800×600 by default).
- **Disposable.** A desktop builder has everything every builder has: no inbound access of any
  kind (no RDP, no SSH, no inbound rule), the guard (3-hour lifetime, 20 minutes idle), spot
  first, terminated by `sweep`. No process of a desktop run outlives it (the logoff); what the
  user's profile starts at logon runs in each fresh session (see the threat model).
- **The command's environment.** `CONSOLE_DESKTOP=windows`, and `CONSOLE_SCREENSHOTS` names the
  screenshot directory, where a test may save named screenshots of its own.

### Desktop builders (Linux, `--desktop`)

A Linux builder serves one run, so its desktop is made by the run's job, as the standard user
`runner`, and ends with it:

- **The display.** An X server in memory (Xvfb, display `:99`, 1920×1080×24), or with `--sway` a
  headless sway (Wayland; wlroots' headless backend with the pixman renderer; no Xwayland).
  GPUI renders through Vulkan; the builders have no GPU, so the job points the Vulkan loader at
  Mesa's software rasterizer lavapipe (`VK_ICD_FILENAMES`), and the job log names the device
  (`llvmpipe`).
- **D-Bus and AT-SPI.** The session runs in a D-Bus session of its own (`dbus-run-session`), and
  the job switches the AT-SPI bus on (`org.a11y.Status.IsEnabled`), so a GPUI window exposes its
  accessibility tree, as it does for Orca; `gdbus` reads it.
- **Screenshots.** Every 5 seconds when the screen changed, at most 100 (ImageMagick's `import`,
  or `grim` on sway), in `screenshots/` of the results; the command finds the directory in
  `CONSOLE_SCREENSHOTS` and its desktop in `CONSOLE_DESKTOP` (`x11` or `sway`). Root only makes
  the empty directory (`/var/console/runs/<run>.screenshots`) and gives it to `runner`; `runner`'s
  own upload sends it.
- **Input.** `xdotool` (XTEST) on X11, `wtype` on sway; IBus with Mozc (Japanese) is installed,
  not started.
- **User manager (`--user-manager`, with or without `--desktop`).** Root lets `runner` linger
  (`loginctl enable-linger runner`), so logind starts its systemd user manager; the command gets
  its runtime directory and session bus (`XDG_RUNTIME_DIR=/run/user/<uid>`,
  `DBUS_SESSION_BUS_ADDRESS`), and with `--desktop` the desktop uses that bus. At the end of the
  run the job turns lingering off and ends the user's session before its hygiene. It is a user
  manager without a graphical login: evidence from it is labelled so.

### WSL builders (Windows, `--wsl`)

WSL2 needs a hypervisor. Since February 2026 EC2 offers nested virtualization on virtual
instances of the 7i and 8i families (not on 6i, which the standard choice usually picks):

- **The builder.** The cheapest Windows candidate whose type reports `nested-virtualization`
  (`describe-instance-types`; in eu-north-1 c7i.2xlarge and m7i.2xlarge, and with `--desktop`'s
  32 GiB floor m7i.2xlarge), launched with `CpuOptions.NestedVirtualization=enabled` (a dry-run
  launch on 2026-11-21 confirmed that spot accepts it for c7i and m7i, and that EC2 refuses it
  for c6i). Spot first, as every run; tagged `ConsoleHardware=nested`, so only WSL runs take it
  warm, one at a time. There is no extra charge for nested virtualization.
- **The image** `windows-wsl` (`remote ami build --os windows --wsl`, tag `ConsoleImage=wsl`):
  the Windows image plus the features Microsoft-Windows-Subsystem-Linux and
  VirtualMachinePlatform, the pinned WSL package (`pins::WSL`, MSI from Microsoft's GitHub
  releases), and the pinned Ubuntu 24.04 root file system (Canonical's WSL image, checked
  against Canonical's `SHA256SUMS`) in `C:\console-dev\wsl\` (read-only for the user). It is
  baked on a nested-capable builder in two parts: the first installs everything and restarts the
  instance (the features need it); the second checks that the features are on, that `wsl.exe`
  is the pinned version and the root file system the pinned one, logs whether Windows'
  hypervisor started at that boot, then resets EC2Launch as every Windows bake does.
- **Each run.** WSL distributions belong to a Windows user, so the run's own task, as
  `console-runner` (batch logon, or the desktop session with `--desktop`), unregisters every
  distribution an earlier run registered (deleting its disk), imports a fresh `Ubuntu` into the
  run's directory, adds the default user `runner` (not root, no sudo; `/etc/wsl.conf`), logs `id`
  and `uname -a` from it, and names it in `CONSOLE_WSL_DISTRO`; the run ends with `wsl --shutdown`.
- **Bare metal (`--wsl --bare-metal`).** The fallback if WSL2 fails under nested virtualization:
  c7i.metal-24xl or m7i.metal-24xl (96 vCPUs; about $4.9 an hour on spot and $8–9 on demand for
  Windows in eu-north-1), from the same image. Never chosen otherwise. The builder serves the run
  alone and lives its timeout plus 50 minutes; bare-metal launches may take at most 240 minutes
  of builder lifetime per UTC day together (each launch is charged its whole lifetime when it is
  made, in `leases/metal-<date>/` of the bucket, under the launch lock); a launch beyond that is
  refused.
- **The musl targets** of the WSL agent (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`)
  are in every Windows image.

### GPU builders (Windows, `--desktop --gpu`)

For the frame-time measurements on real graphics hardware (M-02, M-03, M-06; the human approved
about 3 hours in total):

- **The builder.** A Windows desktop builder on g4dn.2xlarge, g5.2xlarge, or g6.2xlarge (NVIDIA
  T4, A10G, L4; 8 vCPUs, 32 GiB), the cheapest on spot first (g4dn.2xlarge, about $0.45 an hour on
  spot and $1.17 on demand in eu-north-1). GPU capacity is often missing in a zone, so a GPU (or
  bare-metal) launch tries every type and zone on spot, then every one on demand. Never chosen
  otherwise. It serves the run alone, is terminated after it, and lives its timeout plus 50
  minutes; GPU launches take at most 180 minutes of builder lifetime per UTC day together; the
  budget guard and the builder limit apply. `remote status` shows its kind
  (`windows+desktop+gpu`) and its cost per hour.
- **The driver.** NVIDIA's GRID driver for Windows Server 2025 from AWS's driver bucket for EC2,
  pinned in `pins::NVIDIA_GRID` (grid-20.2, 596.86) by its object version and its SHA-256. The
  run's client copies that version (only while it has the pinned ETag) into the farm's bucket
  (`bundles/nvidia/<version>/`, once every three days), with S3 computing the copy's SHA-256,
  and uses a copy only when S3 reports the pinned SHA-256; the builder's user data downloads it,
  checks its SHA-256 (`Get-FileHash`) and NVIDIA's Authenticode signature,
  installs it silently, turns GRID's license page and the driver's "NVIDIA Control Panel is not
  found" notification off (AWS licenses GRID on EC2), and switches the
  Microsoft Basic Display Adapter off, so that the GPU is the desktop's adapter (GPUI renders on
  the first DXGI adapter and logs it: `Using GPU: …`); the desktop setup's restart then starts
  the driver. A failure fails the desktop probe with the reason.

### Trial builds (Windows, `remote try`)

A build the developer can try on their own PC, made by the farm and downloaded, never started
by the command. `cargo xtask remote try [--wp <id>] [--timeout <min>]` (default 120 minutes;
refused with uncommitted changes):

- **The builder.** One of its own, launched for this build from the current Windows image, on
  demand (the build runs for most of an hour), with the GPUI memory floor (32 GiB), tagged
  `ConsoleReuse=no` and `Purpose=<wp>` (default `try`), terminated at the end: no earlier run
  has used it. Cap, budget guard, guard, lease, and `sweep` apply as to every builder.
- **The build.** The ordinary Windows job (run files, the user's password task, hygiene); its
  work part (`scripts/trial.rs`) runs as `console-runner`: `cargo build --release --locked -p
  console -p console-gui -p consoled -p console-host` in a fresh clone of the bundle, with **no
  compiler cache** (no `sccache`; every `RUSTC_WRAPPER` variable cleared; the image's cargo
  configuration is empty and read-only) and a **new target directory** (the job fails if it
  exists). What reaches the PC is compiled from the commit's source and the image alone (the
  toolchain, the dependency sources, and the pinned libraries: libghostty-vt, which
  `console-terminal` links, and the ConPTY pair).
- **The package.** `console.exe` (the command line; without a command it starts the window),
  `console-gui.exe` (the window, ADR-117), `consoled.exe`, `console-host.exe`; the pinned ConPTY
  pair at `conpty\<version>\x64\` beside them, where a release build looks for it (spec §5.8 MUST 1);
  and each Visual C++ runtime library a shipped file imports (`dumpbin /dependents`), from the
  pinned Build Tools' redistributable files (`pins::VC_REDIST`), checked against its SHA-256 in
  `pins::VC_RUNTIME`, its own imports checked in turn. Every other import must be on the
  explicit list of Windows 10 22H2 libraries and API sets (`scripts::trial::WINDOWS_DLLS`), or
  the build fails; a new name joins the list once it is confirmed on Windows 10 22H2.
- **The list, through SSM.** The job writes the list of the package's files (`commit <id>`,
  then `<sha256>  <path>` per file) into a third run file, which SYSTEM opened before the user
  had any access, reads through its handle after the run, and keeps in `C:\console\kept\<run>`
  (SYSTEM's). The client then sends a second, short command to the same builder that prints the
  kept list, and reads it with `get-command-invocation` of that command on that instance: SSM's
  own report, not the bucket or the log group, which every builder may write. The build's exit
  code is likewise SSM's (the job's response code). The commit on the list must be the one the
  client resolved before it made the bundle; the notes name that commit.
- **The download.** The client lists `results/<run>/package/` first (`list-objects-v2`): plain
  keys only, each with its size and ETag, at most 64 objects and 512 MiB, exactly the files on
  the list. It downloads each listed key with `s3api get-object --if-match <its listed ETag>`
  (S3 refuses an object replaced since the listing, so no more bytes arrive than the listing
  showed; the size S3 reports and the size on disk must be the listed one) into
  `try\.<run>.partial\` below the developer cache root
  (`%LOCALAPPDATA%\console-dev`, or `CONSOLE_DEV_CACHE`) and checks the folder: exactly the
  listed files, no links (a symbolic link or junction is refused), each with its listed
  SHA-256, and nothing but the four programs, the ConPTY pair with the hashes of
  `console_pty::pin`, and pinned runtime libraries. Then it writes `SHA256SUMS` (the list) and a
  `README.txt` (what the build is, how to start it, how to stop everything it started with a
  `Get-Process console, console-gui, consoled, console-host … | Stop-Process` line that matches
  only programs started from that folder, how to remove it), and renames the folder to `try\<run>\`. A failed check deletes the folder,
  retrying a few times, and names it if it stays; an interrupted command leaves at most the
  `.partial` folder, never a `try\<run>\` that was not checked. The run's log, `job.log` (the
  build, each file's imports, the list), and `summary.txt` are in `target/remote/<run>/` (for
  reading only; nothing trusts them).
- **Its own channel.** Started with the line `README.txt` and the summary give, the package
  runs on the release channel `try-<run>` with `--data-dir <folder>\data`, so it has its own
  endpoint, lock, and data (spec §6.8) and never touches another Console, a development
  instance on the `dev` channel included. `console.exe` passes both options on to the window
  it starts. Started any other way (a double-click on `console.exe` or `console-gui.exe`), it
  runs on `stable` with Console's default data folder; `README.txt` says so.
- **Nothing runs locally.** The command uploads a bundle, downloads, hashes, and writes the
  notes; it starts nothing of the package.

### Fresh machine (Windows, `remote fresh`)

The M0 exit check (spec §17: a fresh Windows machine with the documented prerequisites can
clone, build, test, and run a dev instance) runs the README's steps on a machine that has none
of its tools. `cargo xtask remote fresh [--wp <id>] [--from <step>] [--until <step>] [--keep]
[--instance <id> --from <step>]`:

- **The machine.** The latest Windows Server 2025 **base** image (not a builder image), launched
  like every builder: cap, budget guard, tags, guard, lease, `sweep`, on demand (the check runs about an hour, and spot interruptions
  cost two attempts), 32 GiB floor.
  It is tagged `ConsoleReuse=no` and `Purpose=fresh-<wp>`, so no other run takes it, and it is
  terminated at the end (with `--keep`, only when the check succeeded; `--instance` continues on
  a kept machine, which `remote fresh` itself tagged). Its user data is the desktop builder's:
  the guard, then, because the base image has no standard user, `console-runner` (member of
  `Users` only) and `C:\r`, then the auto-logon and one restart.
- **Steps.** `farm` (SYSTEM: the AWS CLI, pinned in `pins.rs`; the farm's own tool, not a README
  prerequisite), `git` and `build-tools` (SYSTEM, the README's administrator-level installs,
  pinned by version and SHA-256 from `pins.rs`), then as `console-runner` in its desktop
  session `rustup`, `clone` (the run's git bundle in place of GitHub), `bootstrap`, `conpty`,
  `vt`, `build`, `ci`, `dev` (daemon and application on the `dev` channel, with screenshots),
  `procenv`. The scripts are `scripts/fresh/*.ps1`, read from the committed `HEAD` that travels;
  each is the README's command and nothing more.
- **Jobs.** The steps form two jobs, the SYSTEM steps and then the user's. Each job is the
  ordinary Windows job (`WINDOWS_JOB`: run files, handles, hygiene, the interactive task,
  unchanged); only the part that runs as the work differs (`scripts/fresh.rs`): it runs the
  steps one after the other in a child PowerShell and logs `== step <name>: exit, seconds,
  disk, downloaded` for each. The user's part uploads its own results.
- **Rule kept.** SYSTEM never runs on a machine where the user has run code: every SYSTEM step
  comes before the first step of the user (`phases` refuses any other order), and SYSTEM steps
  keep their downloads in `C:\console\dl`, which the user cannot write.
- **Results.** `target/remote/<run>/<job>/` with `job.log`, `exit-code`, and
  `screenshots-dev/*.png`; `summary.txt` lists the steps.

### Builder permissions

The instance profile `console-builder-<region>` carries two policies, nothing else:

| Policy | Grants |
|---|---|
| `console-builder-ssm-<region>` (customer-managed) | `ssm:UpdateInstanceInformation` on this account's instances in the region (the agent reports the builder online); `ec2messages:GetEndpoint`, `GetMessages`, `AcknowledgeMessage`, `DeleteMessage`, `FailMessage`, `SendReply` (the agent receives a Run Command message, confirms or rejects it, and reports the result); `ssmmessages:CreateControlChannel`, `OpenControlChannel` (current agents take commands over the message gateway's control channel). No parameters, documents, associations, inventory, patching, or Session Manager data channels. |
| `console-builder-access` (inline) | read `bundles/` and `cache/`, write `results/` and `cache/` in the project bucket; list the bucket; write command output to `/console/remote`. |

## Images

| OS | Base | Baked in |
|---|---|---|
| `linux-arm64`, `linux-x64` | Ubuntu 24.04 LTS (Canonical's SSM parameter) | build-essential, pkg-config, git, bash, zsh, fish, musl-tools, the cross C compiler for the other architecture (configured as its linker), GPUI's build dependencies (fontconfig, FreeType, Wayland, xkbcommon with X11, X11/XCB, the Vulkan loader and headers), the desktop runs' packages (Xvfb, x11-utils, xdotool, ImageMagick, sway, wtype, grim, Mesa's Vulkan drivers with lavapipe, vulkan-tools, dbus with the user session bus, at-spi2-core, gdbus, IBus with Mozc, Noto CJK and colour emoji fonts), Neovim and Python 3 (Scenarios D and E), PowerShell 7 (pinned release archive, `/opt/microsoft/powershell/7`, `pwsh` on the PATH), AWS CLI, Rust from `rust-toolchain.toml` with its components and the §13.5 Linux and toolchain-file targets, cargo-nextest, cargo-deny, sccache; the dependency cache of the baked commit; libghostty-vt for `aarch64-unknown-linux-gnu` and `x86_64-unknown-linux-gnu` in `/opt/console-dev`; user `runner`; the guard. The bake fails unless lavapipe is a Vulkan device. |
| `windows` | Latest Windows Server 2025 base (`ami-windows-latest`), SSM preinstalled | AWS CLI, Git for Windows (Git Bash), PowerShell 7, Neovim and Python 3 on the machine Path (the programs of Scenarios D and E; Git Bash is that of F and G), Visual Studio Build Tools (MSVC x64 and ARM64, Windows 11 SDK), Rust with `aarch64-pc-windows-msvc`, the musl targets of the WSL agent, and the toolchain-file targets, cargo-nextest, cargo-deny, sccache; the dependency cache of the baked commit; the pinned ConPTY pair and libghostty-vt for `x86_64-pc-windows-msvc` in `C:\console-dev`; user `console-runner` with the input methods and desktop settings above; the guard; the hydration task |
| `windows-wsl` (`--wsl`) | The same | Everything of `windows`, plus the WSL features, the pinned WSL package, and the pinned Ubuntu 24.04 root file system (see "WSL builders") |

**Never sweep, prune, or bake Windows with an xtask older than the image kinds** (M3-02). An
older build knows one current image per OS: it would take `windows-wsl` (tagged
`ConsoleOs=windows`) for the current Windows image when it is the newer one, so its `sweep` or
`ami prune` would deregister the plain Windows image, its `ami build --os windows` would
deregister `windows-wsl`, and its Windows runs would boot the WSL image. Every build from M3-02 on
keeps one current image per OS and kind (an image with `ConsoleImage` is never the plain one).

Every downloaded tool is pinned by version and SHA-256 in `xtask/src/remote/pins.rs`; a
mismatch fails the bake. To update a tool, change its version, URL, and hash there and rebake.
The Windows bake checks the scenario tools twice: their versions as SYSTEM by full path
(`nvim --version`, `python --version`, Git Bash's `bash --version`), and as `console-runner`
the way a shell session finds them (Neovim and Python by name on the machine Path, Git Bash at
`C:\Program Files\Git\bin\bash.exe`). It then registers the hydration task, runs it once, and
fails unless its log ends with `done`.

**Checking a new Windows image as the runner.** A run on a builder of its own can show what a
fresh builder gives the standard user, through cargo's runner setting (the program cargo starts
a binary with) and Git Bash; the script may contain no quotes:

```
cargo xtask remote run --os windows --exclusive --wp <id> -- --config "target.x86_64-pc-windows-msvc.runner=['C:\Program Files\Git\bin\bash.exe', '-c', 'cat /proc/uptime; nvim --version | head -1; python --version; bash --version | head -1; time pwsh -NoProfile -NonInteractive -Command exit; cat /c/console/hydrate.log']" run -p xtask
```
The pinned libraries are built by the bake with the repository's own `cargo xtask conpty` and
`cargo xtask vt` from the commit the image was baked from (tag `ConsoleCommit`): the same
pinned downloads, SHA-256 checks, and build as on a developer's PC (pins in
`crates/console-pty/src/pin.rs` and `crates/console-terminal/vt_pin.rs`). Root and SYSTEM run
no code of the repository: the standard user runs `cargo fetch`, `cargo xtask conpty`, and
`cargo xtask vt` into a staging directory of its own; once none of its processes is left,
root/SYSTEM copies only the plain files a build uses (the ConPTY pair; each library's static
library, headers, and stamp; a link in them or on the way to them fails the bake) into the developer cache and checks them
there: the ConPTY pair against its SHA-256 pins, each library's stamp against the stamp of the
pinned inputs. (A library is built, not downloaded, so it has no hash of its own to check; its
stamp names what it was built from, and the bake builder runs nothing else.) The user then
deletes its staging directory itself, and before the image is made it empties its profile
(Windows: everything but the registry hives its own logon holds open, which stay, with what the
build wrote to its registry) or its home directory, which is filled again from `/etc/skel`, and
its crontab is removed (Linux), so the build directories, Zig, the downloads, and whatever the
build left in the user's own files stay out of the image. (Deleting the Windows profile, and
locking the user's environment keys in the image, were tried and dropped: the profile service
kept the hives loaded for more than 10 minutes after the user's last task, in three bakes.) Ubuntu packages are
verified by their archive signatures. The guard holds no instance-specific value, so the copy
in an image is right for every builder launched from it. The Windows image is made after
`EC2Launch reset`, so user data runs on every builder.

## What may remain between sessions

After `remote sweep --all`, only these remain (none of them runs anything):

| Resource | Cost |
|---|---|
| bucket `console-build-<account>-<region>` | S3 storage; transient prefixes expire after 3 days, `cache/` after 14 |
| current image per OS and its snapshot | EBS snapshot storage (about $0.05 per GB-month of used blocks) |
| log group `/console/remote` | log storage, 7-day retention (cents) |
| IAM role, instance profile, and policy `console-builder-…-<region>`, security group `console-builder`, default VPC | free |

`remote status` lists all of it with estimates.

## Full teardown

```
cargo xtask remote sweep --all
cargo xtask remote ami list            # then for each image:
aws ec2 deregister-image --image-id <ami>
aws ec2 delete-snapshot --snapshot-id <snap>
aws s3 rb s3://console-build-<account>-<region> --force
aws logs delete-log-group --log-group-name /console/remote
aws iam remove-role-from-instance-profile --instance-profile-name console-builder-<region> --role-name console-builder-<region>
aws iam delete-instance-profile --instance-profile-name console-builder-<region>
aws iam delete-role-policy --role-name console-builder-<region> --policy-name console-builder-access
aws iam detach-role-policy --role-name console-builder-<region> --policy-arn arn:aws:iam::<account>:policy/console-builder-ssm-<region>
aws iam delete-role --role-name console-builder-<region>
aws iam list-policy-versions --policy-arn arn:aws:iam::<account>:policy/console-builder-ssm-<region>
aws iam delete-policy-version --policy-arn … --version-id <each non-default version>
aws iam delete-policy --policy-arn arn:aws:iam::<account>:policy/console-builder-ssm-<region>
aws ec2 delete-security-group --group-id <sg>   # remote status lists it
```

If `setup` created the region's default VPC (it then carries `Project=console`), delete it last
in the console's VPC page ("Delete VPC" removes its subnets and internet gateway). Add
`--profile` and `--region` to each `aws` command as needed.

## Limits

- Only committed code travels (`--allow-dirty` sends `HEAD` and warns).
- Interrupting `remote run` locally (Ctrl+C) leaves the remote command running; the builder then
  goes idle and powers off, or `remote sweep` removes it.
- When SSM kills a Windows job at its timeout, the job's last steps do not run: its task stays
  registered until the next run on that builder removes it or the builder ends.
- The images' developer cache is read-only for the builds: `cargo xtask vt --target <t>` for a
  target an image does not carry fails on a builder.
- Linux GPUI crates build natively on the Linux images; a cross check of them for the other
  Linux architecture needs that architecture's GPUI libraries, which the images do not carry.
- Costs printed by `status` are estimates (spot prices now; on-demand prices from the Price
  List API, without the public IPv4 address's share of free tier or discounts).

## Reference builders and `cargo xtask bench`

Performance numbers (spec §1.5) are measured on fixed reference hardware: `remote run
--exclusive --instance-type <type>`. `--exclusive` gives the run a builder of its own,
terminated afterwards (the rule Linux builders follow anyway, and Windows builders do not unless
asked), so nothing else runs on the instance while it measures. `--instance-type` launches
exactly that type and never another; it needs `--exclusive`, and it must be one of the OS's
candidates (`remote prices`), so the option cannot be used to start an arbitrary type. Spot and
on-demand both count as the same type (spot first, as for every run); a type that is not offered
or fails the memory floor fails the launch. The budget guard and the builder limit apply as
always.

`cargo xtask bench [--os windows|linux-arm64] [--metric <id>]… [--save-baseline]` wraps it: the
reference types are `c7g.4xlarge` (linux-arm64) and `c7i.2xlarge` (windows), one `cargo bench`
for the four bench targets, results in `benchmarks/results/<os>/`, baselines in
`benchmarks/baselines/<os>/`; the gate and the measured spreads are in `docs/progress/bench.md`.
`--metric M-08` (the output flood, which writes about a gigabyte through the store) also asks
for a 20 GiB scratch volume and keeps its stores there (see `--scratch-volume` above), so the
measurement does not depend on how far the builder's root volume has been restored.
