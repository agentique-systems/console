//! `cargo xtask remote`: builds, tests, and benchmarks on disposable AWS EC2 builders, so that
//! the developer's PC is not the build machine and Linux runtime tests run from M0 (spec §13.5
//! "everything else is a `cargo xtask` subcommand", §13.1 Linux runtime evidence, §15 test
//! layers).
//!
//! # Mechanism (one of each)
//!
//! - **AWS access:** the AWS CLI v2 as a subprocess with `--output json` ([`aws`]). Profile and
//!   region come from flags, then `AWS_PROFILE`/`AWS_REGION`, then `.console-dev/remote.toml`
//!   in the main checkout ([`config`]). An expired SSO session stops everything and prints the
//!   login command; this tool never logs in.
//! - **Code in:** a `git bundle` of `HEAD` uploaded to the project bucket. **Commands:** SSM
//!   Run Command, its output streamed through the project's CloudWatch log group. **Results
//!   out:** the job uploads them to the bucket; `run` downloads them to `target/remote/<run>/`.
//!   No SSH, no inbound ports, no key pairs, IMDSv2 only.
//! - **Builders:** spot first, on-demand only when spot capacity is missing ([`builder`]).
//!   Linux builders, image bakes, and `--as-system` runs get a builder of their own that is
//!   terminated afterwards; other Windows runs share warm builders through S3 leases
//!   ([`lease`]). Every builder destroys itself: shutdown behaviour `terminate` and a guard that
//!   survives reboots and powers off at the instance's `ExpiresAt` tag or when idle
//!   ([`scripts`], "Self-destruct"). The user's command runs as a standard user.
//! - **Money:** a launch is refused beyond `max_builders` running builders (default 6), when the
//!   budget cannot be read (cached for an hour), or at 80 % of its limit ([`budget`]). `sweep`
//!   removes everything billable except the bucket, the current image per OS, and the free IAM,
//!   security-group, and log-group resources; `sweep --all` needs nothing from S3.
//!
//! Every resource is tagged `Project=console`, `Owner=console-orchestrator`, `Purpose`, and
//! `ExpiresAt` ([`tags`]); destructive actions act only on resources that carry the project
//! tag.

use std::path::PathBuf;

use anyhow::Context as _;

mod ami;
mod aws;
mod budget;
mod builder;
mod clock;
mod config;
mod fresh;
mod lease;
mod pins;
pub(crate) mod prices;
mod run;
mod scripts;
mod setup;
mod status;
mod tags;
mod trial;

use aws::Aws;

/// Arguments for `cargo xtask remote`.
#[derive(clap::Args, Debug)]
pub struct Args {
    /// AWS CLI profile. Default: `AWS_PROFILE`, then `profile` in `.console-dev/remote.toml` of
    /// the main checkout.
    #[arg(long, global = true, value_name = "NAME")]
    profile: Option<String>,

    /// AWS region. Default: `AWS_REGION`, then `region` in `.console-dev/remote.toml`.
    #[arg(long, global = true, value_name = "REGION")]
    region: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Create or verify the bucket, IAM role and instance profile, security group, log group.
    Setup,
    /// Run cargo on a builder: `remote run --os linux-arm64 -- nextest run -p console-domain`.
    Run(run::Args),
    /// The fresh-machine check of milestone M0: the README's steps on a new Windows Server.
    Fresh(fresh::Args),
    /// A trial build for this PC: Windows release build of HEAD, downloaded to
    /// `%LOCALAPPDATA%\console-dev\try\<run>\` and verified (never started).
    Try(trial::Args),
    /// Launch an idle builder (to pre-warm a Windows builder, or to test the self-destruct).
    Launch(builder::LaunchArgs),
    /// List every live resource tagged Project=console, with age and estimated cost.
    Status,
    /// Terminate idle builders, delete leftovers, and verify that nothing billable remains.
    Sweep(status::SweepArgs),
    /// Builder images: `build`, `list`, `prune`.
    Ami(ami::Args),
    /// Print the instance candidates and the choice per OS.
    Prices(prices::Args),
    /// Month-to-date spend of the build-farm budget and its share of the limit.
    Cost,
}

/// Runs `cargo xtask remote`. `run` exits the process with the remote command's status.
pub fn run(args: Args) -> anyhow::Result<()> {
    let ctx = Ctx::new(args.profile, args.region)?;
    match args.command {
        Command::Setup => setup::run(&ctx),
        Command::Run(run_args) => {
            let code = run::run(&ctx, run_args)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Command::Fresh(fresh_args) => {
            let code = fresh::run(&ctx, fresh_args)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Command::Try(try_args) => {
            let code = trial::run(&ctx, try_args)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Command::Launch(launch_args) => builder::launch_command(&ctx, launch_args),
        Command::Status => status::status(&ctx),
        Command::Sweep(sweep_args) => status::sweep(&ctx, sweep_args),
        Command::Ami(ami_args) => ami::run(&ctx, ami_args),
        Command::Prices(price_args) => prices::run(&ctx, price_args),
        Command::Cost => budget::cost_command(&ctx),
    }
}

/// The operating system and architecture of a builder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Os {
    /// Ubuntu 24.04 LTS on Graviton (`aarch64-unknown-linux-gnu`): Linux runtime tests.
    #[value(name = "linux-arm64")]
    LinuxArm64,
    /// Ubuntu 24.04 LTS on x86_64, for the rare x86_64 runtime need.
    #[value(name = "linux-x64")]
    LinuxX64,
    /// The latest Windows Server base image with SSM, on x86_64.
    #[value(name = "windows")]
    Windows,
}

impl Os {
    /// Every OS, in display order.
    pub const ALL: [Os; 3] = [Os::LinuxArm64, Os::LinuxX64, Os::Windows];

    /// The name used on the command line and in the `ConsoleOs` tag.
    pub fn name(self) -> &'static str {
        match self {
            Os::LinuxArm64 => "linux-arm64",
            Os::LinuxX64 => "linux-x64",
            Os::Windows => "windows",
        }
    }

    /// Parses [`Os::name`].
    pub fn from_name(name: &str) -> Option<Os> {
        Os::ALL.into_iter().find(|os| os.name() == name)
    }

    /// True for Windows.
    pub fn is_windows(self) -> bool {
        self == Os::Windows
    }

    /// The EC2 architecture name of the builder.
    pub fn ec2_arch(self) -> &'static str {
        match self {
            Os::LinuxArm64 => "arm64",
            Os::LinuxX64 | Os::Windows => "x86_64",
        }
    }

    /// The product description used by the spot price history.
    pub fn product_description(self) -> &'static str {
        if self.is_windows() { "Windows" } else { "Linux/UNIX" }
    }

    /// Public SSM parameter that names the current base image.
    pub fn base_image_parameter(self) -> &'static str {
        match self {
            Os::LinuxArm64 => {
                "/aws/service/canonical/ubuntu/server/24.04/stable/current/arm64/hvm/ebs-gp3/ami-id"
            }
            Os::LinuxX64 => {
                "/aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id"
            }
            Os::Windows => "/aws/service/ami-windows-latest/Windows_Server-2025-English-Full-Base",
        }
    }

    /// Windows builders are kept warm for later runs, one run at a time; Linux builders serve
    /// one run.
    pub fn reuses_builders(self) -> bool {
        self.is_windows()
    }

    /// Size of the gp3 root volume in GiB (also the size of the image's snapshot).
    pub fn volume_gib(self) -> u32 {
        if self.is_windows() { 100 } else { 50 }
    }

    /// The SSM document that runs a script on this OS.
    pub fn ssm_document(self) -> &'static str {
        if self.is_windows() { "AWS-RunPowerShellScript" } else { "AWS-RunShellScript" }
    }
}

/// Resolved settings and the names derived from the account, shared by every subcommand.
pub struct Ctx {
    /// The AWS CLI, bound to the profile and region.
    pub aws: Aws,
    /// The 12-digit account ID (never printed in reports; part of the bucket name).
    pub account: String,
    /// The ARN partition (`aws` in commercial regions).
    pub partition: String,
    /// The region every resource lives in.
    pub region: String,
    /// The `console-build-farm` budget (or the name configured in `remote.toml`).
    pub budget: String,
    /// The most Console builders that may run at once (`max_builders` in `remote.toml`).
    pub max_builders: u32,
    /// `.console-dev/` of the main checkout: configuration and the budget cache.
    pub dev_dir: PathBuf,
    /// The checkout this command runs in: its `HEAD` is what `run` sends.
    pub root: PathBuf,
}

/// The git checkout that contains the current directory, so that a copy of this binary run from
/// any worktree sends that worktree's `HEAD`; `None` outside a checkout.
pub(crate) fn checkout_root() -> Option<PathBuf> {
    let out =
        std::process::Command::new("git").args(["rev-parse", "--show-toplevel"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let top = String::from_utf8(out.stdout).ok()?;
    let top = top.trim();
    (!top.is_empty()).then(|| PathBuf::from(top))
}

impl Ctx {
    fn new(profile: Option<String>, region: Option<String>) -> anyhow::Result<Ctx> {
        let root = checkout_root().unwrap_or_else(crate::hygiene::workspace_root);
        let settings = config::load(&root, profile, region)?;
        let cli = aws::find_cli().context(
            "AWS CLI v2 not found: put `aws` on PATH or set CONSOLE_AWS_CLI to its full path",
        )?;
        let aws = Aws::new(cli, settings.profile, settings.region.clone());
        let identity = aws.json(["sts", "get-caller-identity"])?;
        let account = aws::str_at(&identity, "/Account").context("sts: no Account")?.to_string();
        let arn = aws::str_at(&identity, "/Arn").unwrap_or("arn:aws:");
        let partition = arn.split(':').nth(1).unwrap_or("aws").to_string();
        Ok(Ctx {
            aws,
            account,
            partition,
            region: settings.region,
            budget: settings.budget,
            max_builders: settings.max_builders,
            dev_dir: settings.dev_dir,
            root,
        })
    }

    /// The project bucket: `console-build-<account>-<region>`.
    pub fn bucket(&self) -> String {
        format!("console-build-{}-{}", self.account, self.region)
    }

    /// IAM role and instance profile of the builders (IAM is global; the name carries the
    /// region so that the role's bucket grant cannot be overwritten from another region).
    pub fn role_name(&self) -> String {
        format!("console-builder-{}", self.region)
    }

    /// The customer-managed policy that lets the SSM agent on a builder take commands (it
    /// replaces `AmazonSSMManagedInstanceCore`; see [`setup::agent_policy`]).
    pub fn agent_policy_arn(&self) -> String {
        format!(
            "arn:{}:iam::{}:policy/console-builder-ssm-{}",
            self.partition, self.account, self.region
        )
    }
}

/// Name of the builders' security group (no inbound rules).
pub const SECURITY_GROUP: &str = "console-builder";

/// CloudWatch log group that receives the SSM command output (7-day retention).
pub const LOG_GROUP: &str = "/console/remote";
