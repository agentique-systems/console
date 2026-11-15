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
  ```

- A budget named `console-build-farm` (or the configured name) filtered on the cost allocation
  tag `Project=console`. Launches are refused at 80 % of its limit; there is no override.
- Once per account and region: `cargo xtask remote setup`, then one image per OS you use:
  `cargo xtask remote ami build --os linux-arm64` (about 10 minutes) and
  `--os windows` (about an hour; Visual Studio Build Tools).

Run the tool from the checkout whose `HEAD` you want to build. While the build-slot bootstrap
rule is in force, build xtask once with `pwsh scripts/cargo-slot.ps1 build -p xtask` and run the
binary, so a long remote run does not hold the local build slot.

## Commands

| Command | Does |
|---|---|
| `remote setup` | Creates or verifies the bucket, IAM role and instance profile, security group, log group (and the region's default VPC if it has none). A second run prints `setup: nothing changed`. |
| `remote run --os <linux-arm64\|linux-x64\|windows> [--gpui] [--timeout <min>] [--wp <id>] [--as-system] [--allow-dirty] -- <cargo args>` | Sends `HEAD` as a git bundle, runs `cargo <args>` on a builder in a fresh clone, streams the output, downloads results to `target/remote/<run>/` (`log.txt`, `cargo.log`, `nextest/<profile>/junit.xml`, `criterion/**/*.json`, `sccache.txt`, `exit-code`, `summary.txt`), and exits with cargo's status. |
| `remote launch --os <os> [--lifetime <min>] [--wait]` | Starts an idle builder: pre-warm a Windows builder before a session, or test the self-destruct with a short lifetime (10 to 180 minutes). |
| `remote status` | Every live resource tagged `Project=console`: instances (with the runs holding them), volumes, spot requests, images and snapshots, bucket size, log group size; estimated cost; and the line `summary: running instances: N, unattached volumes: N, open spot requests: N`. |
| `remote sweep [--dry-run] [--all]` | Terminates idle builders (every builder with `--all`: the kill switch), cancels open spot requests, deletes unattached volumes, images older than the current one per OS and their snapshots, and orphan snapshots; then verifies and prints the three counts. Fails if anything billable is left. |
| `remote ami build\|list\|prune --os <os>` | Bakes an image (pinned tools, see below), lists images, deregisters older images and deletes their snapshots. `build` ends with `prune`: at most one current image per OS. |
| `remote prices [--os <os>] [--gpui]` | The candidate table (spot price per vCPU-hour, memory floor) and the choice per OS. |
| `remote cost` | Month-to-date spend of the budget and its share of the limit. |

Examples:

```
cargo xtask remote run --os linux-arm64 -- nextest run -p console-domain
cargo xtask remote run --os linux-arm64 -- check --workspace --target x86_64-unknown-linux-gnu
cargo xtask remote run --os windows -- nextest run -p console-domain
cargo xtask remote run --os windows --gpui -- build -p console
```

## How it works

- **No inbound access.** No SSH, no key pairs, no inbound security-group rules, no Elastic IPs,
  NAT gateways, load balancers, or VPC endpoints. Commands go through SSM Run Command; their
  output goes to the CloudWatch log group `/console/remote` (7-day retention) and is streamed
  from there. Code goes in and results come out through the bucket. IMDSv2 is required.
- **Builders destroy themselves.** Shutdown behaviour `terminate`; a lifetime timer (default
  3 hours; `ExpiresAt` tag); an idle check that powers off after 20 minutes without a running
  command. Linux builders are terminated after their run. Windows builders are reused: a run
  takes a lease (`leases/<instance>/<slot>` in the bucket, S3 conditional writes) on one of two
  working-directory slots of a warm builder that has enough memory and lifetime left, or
  launches a new one.
- **Spot first.** The cheapest spot price per vCPU that meets the memory floor (Linux: 2 GiB per
  vCPU; Windows: 16 GiB, 32 GiB with `--gpui`); up to three spot offers, then on-demand. Never
  GPU, bare metal, Mac hosts, or more than 64 vCPUs. A run whose builder disappears (spot
  interruption) is retried once on a new instance.
- **Standard user.** SSM runs scripts as root or SYSTEM; the cargo command does not. Linux runs it
  as `runner` (no sudo rights) through `sudo -u runner -H`; Windows runs it as the local standard
  user `console-runner` (member of `Users` only, granted "Log on as a batch job") through a
  scheduled task with run level `Limited`: an ordinary Medium-integrity batch logon with its own
  profile (`C:\Users\console-runner`). For each run the job generates a random password on the
  builder, sets it, registers the task with it, and starts it; the password exists only in that
  process and in Task Scheduler's credential store, and a machine-wide mutex serialises this
  between concurrent runs. (Password-less S4U tasks are refused with "Access is denied" when
  SYSTEM registers them for another user.) Every run log starts with the identity (`id`,
  `whoami /user /groups`). `--as-system` runs as root/SYSTEM and is for image or setup steps
  only.
- **Caching.** `sccache` with the bucket's `cache/<os>/` prefix. A slot's working directory has
  the same path in every run, so cache keys that contain paths still hit.
- **JUnit.** If the checkout's `.config/nextest.toml` has no `junit` setting, the job adds
  `[profile.default.junit]` and `[profile.ci.junit]` with `path = "junit.xml"` to the throwaway
  clone (not to the repository).

## Images

| OS | Base | Baked in |
|---|---|---|
| `linux-arm64`, `linux-x64` | Ubuntu 24.04 LTS (Canonical's SSM parameter) | build-essential, pkg-config, git, bash, zsh, fish, musl-tools, the cross C compiler for the other architecture (configured as its linker), AWS CLI, Rust from `rust-toolchain.toml` with its components and the §13.5 Linux and toolchain-file targets, cargo-nextest, cargo-deny, sccache; user `runner` |
| `windows` | Latest Windows Server 2025 base (`ami-windows-latest`), SSM preinstalled | AWS CLI, Git for Windows (Git Bash), PowerShell 7, Visual Studio Build Tools (MSVC x64 and ARM64, Windows 11 SDK), Rust with `aarch64-pc-windows-msvc` and the toolchain-file targets, cargo-nextest, cargo-deny, sccache; user `console-runner` |

Every downloaded tool is pinned by version and SHA-256 in `xtask/src/remote/pins.rs`; a
mismatch fails the bake. To update a tool, change its version, URL, and hash there and rebake.
The Windows image is made after `EC2Launch reset`, so user data runs on every builder; a later
work package can give `console-runner` an auto-logon desktop for GUI tests.

## What may remain between sessions

After `remote sweep --all`, only these remain (none of them runs anything):

| Resource | Cost |
|---|---|
| bucket `console-build-<account>-<region>` | S3 storage; transient prefixes expire after 3 days, `cache/` after 14 |
| current image per OS and its snapshot | EBS snapshot storage (about $0.05 per GB-month of used blocks) |
| log group `/console/remote` | log storage, 7-day retention (cents) |
| IAM role and instance profile `console-builder-<region>`, security group `console-builder`, default VPC | free |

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
aws iam detach-role-policy --role-name console-builder-<region> --policy-arn arn:aws:iam::aws:policy/AmazonSSMManagedInstanceCore
aws iam delete-role --role-name console-builder-<region>
aws ec2 delete-security-group --group-id <sg>   # remote status / describe-security-groups
```

If `setup` created the region's default VPC (it then carries `Project=console`), delete it last
in the console's VPC page ("Delete VPC" removes its subnets and internet gateway). Add
`--profile` and `--region` to each `aws` command as needed.

## Limits

- Only committed code travels (`--allow-dirty` sends `HEAD` and warns).
- Interrupting `remote run` locally (Ctrl+C) leaves the remote command running; the builder then
  goes idle and powers off, or `remote sweep` removes it.
- On Windows a cargo argument may not contain a double quote (Windows PowerShell 5.1 cannot
  pass it to a native program intact); no argument may contain a line break.
- Costs printed by `status` are estimates (on-demand prices are not queried).
