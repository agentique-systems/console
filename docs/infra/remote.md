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
- Once per account and region: `cargo xtask remote setup`, then one image per OS you use:
  `cargo xtask remote ami build --os linux-arm64` (about 10 minutes) and
  `--os windows` (about 30 minutes, most of it the snapshot).

Run the tool from the checkout whose `HEAD` you want to build. While the build-slot bootstrap
rule is in force, build xtask once with `pwsh scripts/cargo-slot.ps1 build -p xtask` and run a
copy of the binary, so a long remote run neither holds the local build slot nor locks the
shared `xtask.exe`.

## Commands

| Command | Does |
|---|---|
| `remote setup` | Creates or verifies the bucket, the IAM role, instance profile, and agent policy, the security group, the log group (and the region's default VPC if it has none). A second run prints `setup: nothing changed`. |
| `remote run --os <linux-arm64\|linux-x64\|windows> [--gpui] [--timeout <min>] [--wp <id>] [--as-system] [--allow-dirty] [--direct-nextest [--prepare "<cargo args>"]] -- <cargo args>` | Sends `HEAD` as a git bundle, runs `cargo <args>` on a builder in a fresh clone as the builder's standard user, streams the output, downloads results to `target/remote/<run>/` (`log.txt`, `cargo.log` on Linux, `job.log` on Windows, `nextest/<profile>/junit.xml`, `criterion/**/*.json`, `sccache.txt`, `exit-code`, `summary.txt`), and exits with cargo's true status. With `--direct-nextest` it runs `cargo-nextest <args>` instead (see below). |
| `remote launch --os <os> [--lifetime <min>] [--wait]` | Starts an idle builder: pre-warm a Windows builder before a session, or test the self-destruct with a short lifetime (10 to 180 minutes). |
| `remote status` | Every live resource tagged `Project=console`: instances (with the runs holding them, or `unknown` when the leases cannot be read), volumes, spot requests, images and snapshots, bucket size, log group size, and the free infrastructure (default VPC, security group, IAM role with its policies, instance profile, agent policy); estimated cost; and the line `summary: running instances: N, unattached volumes: N, open spot requests: N`. |
| `remote sweep [--dry-run] [--all]` | Terminates idle builders (a builder whose leases cannot be read counts as busy); with `--all` (the kill switch) every builder, without reading anything from S3. Then cancels open spot requests, deletes unattached volumes, images older than the current one per OS with their snapshots, and orphan snapshots, and verifies and prints the three counts. Fails if anything billable is left. |
| `remote ami build\|list\|prune --os <os>` | Bakes an image (pinned tools, see below), lists images, deregisters older images and deletes their snapshots. `build` ends with `prune`: at most one current image per OS. |
| `remote prices [--os <os>] [--gpui]` | The candidate table (spot price per vCPU-hour, memory floor) and the choice per OS. |
| `remote cost` | Month-to-date spend of the budget and its share of the limit. |

Examples:

```
cargo xtask remote run --os linux-arm64 -- nextest run -p console-domain
cargo xtask remote run --os linux-arm64 -- check --workspace --target x86_64-unknown-linux-gnu
cargo xtask remote run --os windows -- nextest run -p console-domain
cargo xtask remote run --os windows --gpui -- build -p console
cargo xtask remote run --os windows --direct-nextest -- nextest run -p console-host
cargo xtask remote run --os windows --direct-nextest --prepare "xtask vt" -- nextest run -p console-host --features ghostty
```

**`--direct-nextest`.** On Windows `cargo` puts itself and everything it starts into a job
object with `KILL_ON_JOB_CLOSE` and without breakaway, so a test run through `cargo nextest`
cannot start a process detached the way Console does (spec §6.3, §6.8: `spawn_detached` refuses
with `BreakawayRefused`). With `--direct-nextest` the job runs `cargo-nextest` itself (Windows:
`cargo-nextest.exe nextest run …`; Linux the same, for parity); `cargo-nextest` still builds
through `cargo`, but the test processes are its children, in its per-test job that allows
breakaway. The arguments after `--` are `cargo-nextest`'s and start with `nextest`. `--prepare`
runs one `cargo` command first in the same job (one string, split at whitespace, quoted like the
other arguments), for example `xtask vt` to build libghostty-vt on a builder that serves one run;
a failure ends the run with its status. The timeout bounds both commands together.

## How it works

- **No inbound access.** No SSH, no key pairs, no inbound security-group rules, no Elastic IPs,
  NAT gateways, load balancers, or VPC endpoints. Commands go through SSM Run Command; their
  output goes to the CloudWatch log group `/console/remote` (7-day retention) and is streamed
  from there. Code goes in and results come out through the bucket. IMDSv2 is required.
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
  `exit-code`.
- **Sharing.** Linux builders, image bakes, and the builders of `--as-system` runs serve one run
  and are terminated after it (`ConsoleReuse=no`). Windows builders are reused: a run takes a
  lease (`leases/<instance>/<slot>` in the bucket, S3 conditional writes) on one of two
  working-directory slots of a warm builder that runs the current image and has enough memory
  and lifetime left, or launches a new one. At most `max_builders` (default 6) builders exist
  at once (pending, running, stopping, or stopped); a launch beyond that is refused. Launches
  are serialised through a single-slot lease in the bucket (`leases/launch-lock/0`), held from
  the count until the new instance shows in it, so two launches cannot both pass the limit; a
  lock left by a crashed process frees itself after 10 minutes (a launch waits up to 3).
- **Spot first.** The cheapest spot price per vCPU that meets the memory floor (Linux: 2 GiB per
  vCPU; Windows: 16 GiB, 32 GiB with `--gpui`); up to six spot offers (cheapest first, one per
  type and zone, so usually the two cheapest types in every zone), then on-demand. Never GPU,
  bare metal, Mac hosts, or more than 64 vCPUs. A run whose builder disappears (spot
  interruption) is retried once on a new instance.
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
  Scheduler's credential store, and a machine-wide mutex serialises this between concurrent
  runs. (Password-less S4U tasks are refused with "Access is denied" when SYSTEM registers them
  for another user.) Every run log starts with the identity (`id`, `whoami /user /groups`).
  `--as-system` runs as root/SYSTEM on an exclusive builder and is for image or setup steps
  only.
- **Arguments.** Cargo arguments reach the builder as single-quoted words of a bash array or a
  PowerShell array and are never evaluated as code. On Windows an argument may not contain a
  double quote; no argument may contain a line break.
- **What the user's builds cannot touch.** Builds write only to their toolchain (`/opt/cargo`,
  `C:\rust`), their run's directories, and their profile; nothing root or SYSTEM runs or finds
  by name is among them. Root's part of a Linux job and the guard use a fixed system PATH
  (`/opt/cargo/bin` is only in the build's PATH). The SYSTEM part of a Windows job, the guard,
  and the bake call every program by its full path under a fixed system `Path`, and
  `C:\rust\cargo\bin` is never on the machine Path. `C:\console` (guard, task scripts,
  markers) and `C:\r` have no inherited permissions (SYSTEM and Administrators full control,
  Users read and execute); each run grants `console-runner` Modify on its own slot and output
  directories only. Each image bake fails if any directory on root's PATH or the Windows
  machine Path, or `C:\console` or `C:\r`, is writable by the runner or a group in its token.
- **Links.** The build's results (JUnit, benchmark JSON) are collected and uploaded by the
  user's own process. Linux root uploads only its own output directory (log, status, cache
  statistics); Windows SYSTEM reads only the run's `job.log` and `exit-code`, and only as
  plain files, not reparse points. Uploads use `--no-follow-symlinks`, and trees are deleted
  with `rm -rf` or `rmdir /s` (neither follows links).
- **Caching.** `sccache` with the bucket's `cache/<os>/` prefix. A slot's working directory has
  the same path in every run, so cache keys that contain paths still hit.
- **JUnit.** If the checkout's `.config/nextest.toml` has no `junit` setting, the job adds
  `[profile.default.junit]` and `[profile.ci.junit]` with `path = "junit.xml"` to the throwaway
  clone (not to the repository).

### Builder permissions

The instance profile `console-builder-<region>` carries two policies, nothing else:

| Policy | Grants |
|---|---|
| `console-builder-ssm-<region>` (customer-managed) | `ssm:UpdateInstanceInformation` on this account's instances in the region (the agent reports the builder online); `ec2messages:GetEndpoint`, `GetMessages`, `AcknowledgeMessage`, `DeleteMessage`, `FailMessage`, `SendReply` (the agent receives a Run Command message, confirms or rejects it, and reports the result); `ssmmessages:CreateControlChannel`, `OpenControlChannel` (current agents take commands over the message gateway's control channel). No parameters, documents, associations, inventory, patching, or Session Manager data channels. |
| `console-builder-access` (inline) | read `bundles/` and `cache/`, write `results/` and `cache/` in the project bucket; list the bucket; write command output to `/console/remote`. |

## Images

| OS | Base | Baked in |
|---|---|---|
| `linux-arm64`, `linux-x64` | Ubuntu 24.04 LTS (Canonical's SSM parameter) | build-essential, pkg-config, git, bash, zsh, fish, musl-tools, the cross C compiler for the other architecture (configured as its linker), AWS CLI, Rust from `rust-toolchain.toml` with its components and the §13.5 Linux and toolchain-file targets, cargo-nextest, cargo-deny, sccache; user `runner`; the guard |
| `windows` | Latest Windows Server 2025 base (`ami-windows-latest`), SSM preinstalled | AWS CLI, Git for Windows (Git Bash), PowerShell 7, Visual Studio Build Tools (MSVC x64 and ARM64, Windows 11 SDK), Rust with `aarch64-pc-windows-msvc` and the toolchain-file targets, cargo-nextest, cargo-deny, sccache; user `console-runner`; the guard |

Every downloaded tool is pinned by version and SHA-256 in `xtask/src/remote/pins.rs`; a
mismatch fails the bake. To update a tool, change its version, URL, and hash there and rebake.
The guard holds no instance-specific value, so the copy in an image is right for every builder
launched from it. The Windows image is made after `EC2Launch reset`, so user data runs on every
builder; a later work package can give `console-runner` an auto-logon desktop for GUI tests.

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
- When SSM kills a Windows job at its timeout, the job's cleanup does not run: its task stays
  registered until the next run in that slot replaces it or the builder ends.
- Costs printed by `status` are estimates (on-demand prices are not queried).
