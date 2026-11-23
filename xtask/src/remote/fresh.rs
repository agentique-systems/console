//! `remote fresh`: the fresh-machine check of milestone M0 (spec §17: "a fresh Windows machine
//! with the documented prerequisites can clone, build, test, and run a dev instance").
//!
//! It boots one Windows Server machine from the **base** image (not a builder image), with only
//! what the farm needs to drive it: the SSM agent, the guard, and the standard user
//! `console-runner` logged on to the desktop (the user data of a desktop builder, which also
//! makes the user when the image has none), and then runs the README's steps from
//! `scripts/fresh/` as jobs ([`scripts::fresh`]): the administrator-level installs as SYSTEM,
//! first; everything after them as `console-runner` in its desktop session. The machine is
//! launched like every builder (cap, budget guard, tags, guard, lease, `sweep`), serves this
//! check alone, and is terminated at the end. The repository comes from the run's git bundle in
//! place of GitHub.
//!
//! Each step logs `== step <name>: exit, seconds, disk, downloaded`; the job logs and the
//! screenshots of the `dev` step are downloaded to `target/remote/<run>/<job>/`.
//!
//! With `--os linux-arm64` (or `linux-x64`) the machine boots Canonical's Ubuntu Server 24.04
//! image with the builder guard only, and the README's Linux steps run from
//! `scripts/fresh/linux/` ([`scripts::fresh::linux_job`]): root's first, then the user
//! `runner`'s (F-047 parity, M3-05).

use std::ffi::OsStr;
use std::fs;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};

use super::aws::str_at;
use super::builder::{self, Builder, Launch, Outcome};
use super::lease::{self, S3Store};
use super::scripts::fresh::{self as steps, FreshJob, Step};
use super::scripts::{self, MAX_LIFETIME_MINUTES};
use super::setup::Infra;
use super::{Ctx, Os, ami, clock, run as remote_run, tags};

/// Arguments for `cargo xtask remote fresh`.
#[derive(clap::Args, Debug)]
pub struct Args {
    /// The fresh machine's OS: Windows Server 2025, or Ubuntu Server 24.04.
    #[arg(long, value_enum, default_value = "windows")]
    os: Os,
    /// Work-package ID for the `Purpose` tag (`fresh-<WP>`); default `check`.
    #[arg(long, value_name = "WP")]
    wp: Option<String>,
    /// Run although the checkout has uncommitted changes (only `HEAD` is sent).
    #[arg(long)]
    allow_dirty: bool,
    /// First step to run (default: the first). The steps on Windows: farm, git, build-tools,
    /// rustup, clone, bootstrap, conpty, vt, build, ci, dev, procenv; on Linux: farm, packages,
    /// rustup, clone, bootstrap, vt, build, ci, dev.
    #[arg(long, value_name = "STEP")]
    from: Option<String>,
    /// Last step to run (default: the last).
    #[arg(long, value_name = "STEP")]
    until: Option<String>,
    /// Do not terminate the machine when the check fails (it powers itself off after 20 idle
    /// minutes, or `remote sweep` ends it); continue on it with `--instance`.
    #[arg(long)]
    keep: bool,
    /// Continue on a machine an earlier `--keep` run left, from `--from`, instead of launching.
    #[arg(long, value_name = "ID", requires = "from")]
    instance: Option<String>,
}

/// Whether `builder` is a machine this command left (`--keep`) on `os`: running, tagged
/// `fresh-…`, never shared, and booted from a base image, not from one of the project's own
/// images (so that no builder of another command, whatever its `Purpose`, is ever used for
/// `--instance`).
fn resumable(builder: &Builder, project_images: &[ami::Image], os: Os) -> bool {
    builder.state == "running"
        && builder.os == Some(os)
        && !builder.reusable
        && builder.purpose.starts_with("fresh-")
        && !project_images.iter().any(|image| image.id == builder.image)
}

/// A machine that is continued (`--instance`) takes no SYSTEM (root) step: code of the
/// repository may already have run as the user there, and prepared folders the installers
/// would use.
fn check_resume(os: Os, selected: &[Step], resuming: bool) -> Result<(), String> {
    match selected.iter().find(|s| resuming && s.who == steps::Who::System) {
        Some(step) => Err(format!(
            "step {:?} runs as SYSTEM; a kept machine only continues with the steps of the user              (--from {})",
            step.name,
            steps::first_user_step(os)
        )),
        None => Ok(()),
    }
}

/// The content of `path` at `HEAD` (`None` when the commit has no such file).
fn committed_file(ctx: &Ctx, path: &str) -> anyhow::Result<Option<String>> {
    let output = Command::new("git")
        .current_dir(&ctx.root)
        .args(["show", &format!("HEAD:{path}")])
        .output()
        .context("git show")?;
    if !output.status.success() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8(output.stdout).with_context(|| format!("{path} is not UTF-8"))?))
}

/// The latest base image of `os` (Windows Server 2025, Ubuntu Server 24.04).
fn base_image(ctx: &Ctx, os: Os) -> anyhow::Result<ami::Image> {
    let parameter = ctx.aws.json(["ssm", "get-parameter", "--name", os.base_image_parameter()])?;
    let id = str_at(&parameter, "/Parameter/Value").context("base image parameter")?;
    ami::parse_images(&ctx.aws.json(["ec2", "describe-images", "--image-ids", id])?)
        .into_iter()
        .next()
        .context("base image not found")
}

/// Runs `cargo xtask remote fresh`; returns the exit code of the first failing step (or 0).
pub fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let purpose = format!("fresh-{}", args.wp.as_deref().unwrap_or("check"));
    if !tags::valid_purpose(&purpose) {
        bail!("--wp: letters, digits, and '-' only");
    }
    if remote_run::is_dirty(ctx)? {
        if !args.allow_dirty {
            bail!("the checkout has uncommitted changes; commit them, or pass --allow-dirty");
        }
        eprintln!("warning: uncommitted changes are not sent; the machine gets HEAD only");
    }
    let os = args.os;
    let selected = steps::select(os, args.from.as_deref(), args.until.as_deref())
        .map_err(anyhow::Error::msg)?;
    check_resume(os, &selected, args.instance.is_some()).map_err(anyhow::Error::msg)?;
    let phases = steps::phases(&selected).map_err(anyhow::Error::msg)?;
    // Every script is read from the commit that travels, and filled with the pinned downloads.
    let mut jobs: Vec<Vec<(Step, String)>> = Vec::new();
    for phase in &phases {
        let mut job = Vec::new();
        for step in phase {
            let text = match step.repo_path() {
                Some(path) => Some(
                    committed_file(ctx, &path)?
                        .with_context(|| format!("{path} is not in HEAD"))?,
                ),
                None => None,
            };
            job.push((*step, step.script(os, text.as_deref()).map_err(anyhow::Error::msg)?));
        }
        jobs.push(job);
    }

    let head = remote_run::head(ctx)?;
    let run_id = clock::new_id();
    let dir = ctx.root.join("target").join("remote").join(&run_id);
    fs::create_dir_all(&dir)?;
    println!(
        "fresh {run_id}: {} base image at {head}: {}",
        if os.is_windows() { "Windows Server" } else { "Ubuntu Server" },
        selected.iter().map(|s| s.name).collect::<Vec<_>>().join(", ")
    );
    let infra = Infra::lookup(ctx)?;
    let (_, size) = remote_run::upload_bundle(ctx, &run_id, &dir)?;
    println!("fresh {run_id}: bundle of HEAD uploaded ({} KiB)", size / 1024);

    let store = S3Store::new(&ctx.aws, ctx.bucket());
    let ttl = u64::from(MAX_LIFETIME_MINUTES) * 60 + lease::TTL_MARGIN_SECS;
    let requested = Instant::now();
    let (machine, launched) = match &args.instance {
        Some(id) => {
            let found = builder::list(ctx, "running")?.into_iter().find(|b| &b.id == id);
            let images = ami::list_images(ctx)?;
            match found {
                Some(found) if resumable(&found, &images, os) => (found, false),
                _ => bail!("{id} is not a running machine of `remote fresh --keep`"),
            }
        }
        None => {
            let base = base_image(ctx, os)?;
            println!("fresh {run_id}: from {} ({})", base.id, base.name);
            let launch = Launch {
                os,
                gpui: true,
                image: &base,
                purpose: &purpose,
                lifetime_minutes: MAX_LIFETIME_MINUTES,
                // Never taken by another run, though its user has a desktop.
                reusable: false,
                // Windows: the user's desktop session (auto-logon). Linux: the job makes the
                // `dev` step's X server itself.
                desktop: os.is_windows(),
                // The check runs for about an hour and must not be cut short by a spot
                // interruption (two checks were).
                spot: false,
                instance_type: None,
                scratch_gib: None,
                hardware: crate::remote::prices::Hardware::Standard,
                gpu_driver: None,
            };
            (builder::launch(ctx, &infra, &launch)?, true)
        }
    };
    let lease = match lease::acquire(&store, &machine.id, &run_id, clock::now(), ttl) {
        Ok(Some(held)) => held,
        other => {
            // Only a machine this invocation launched is ended here.
            if launched {
                terminate(ctx, &machine.id);
            }
            bail!("no lease on {}: {other:?}", machine.id);
        }
    };
    let outcome = check_on(ctx, os, &machine, &jobs, &run_id, &dir, requested);
    let failed = outcome.as_ref().map_or(true, |(code, _)| *code != 0);
    if let Err(error) = lease::release(&store, &lease) {
        eprintln!("warning: releasing the lease on {} failed: {error:#}", machine.id);
    }
    if args.keep && failed {
        println!(
            "fresh {run_id}: {} kept; continue with `--instance {} --from <step>` (it powers \
             itself off after 20 idle minutes)",
            machine.id, machine.id
        );
    } else if launched {
        terminate(ctx, &machine.id);
    } else {
        println!(
            "fresh {run_id}: {} was continued, not launched here; it powers itself off",
            machine.id
        );
    }
    let (code, summary) = outcome?;
    let summary = format!(
        "fresh {run_id}: {} {} {}, {}\n{summary}",
        machine.id,
        machine.itype,
        if machine.spot { "spot" } else { "on-demand" },
        if launched { "launched for this check" } else { "continued" },
    );
    print!("{summary}");
    fs::write(dir.join("summary.txt"), &summary)?;
    Ok(code)
}

/// Best-effort termination of the machine (it also ends itself by the guard).
fn terminate(ctx: &Ctx, id: &str) {
    match builder::terminate(ctx, &[id.to_string()]) {
        Ok(()) => println!("builder: terminated {id}"),
        Err(error) => eprintln!(
            "warning: terminating {id} failed: {error:#}; it powers itself off within {} \
             minutes at most, or run `cargo xtask remote sweep`",
            MAX_LIFETIME_MINUTES
        ),
    }
}

/// Waits for the machine (and on Windows its desktop), then runs the jobs in order until one
/// fails; returns the exit code and the lines of the steps' results.
fn check_on(
    ctx: &Ctx,
    os: Os,
    machine: &Builder,
    jobs: &[Vec<(Step, String)>],
    run_id: &str,
    dir: &std::path::Path,
    requested: Instant,
) -> anyhow::Result<(i32, String)> {
    builder::wait_online(ctx, &machine.id, Duration::from_secs(20 * 60))?;
    println!("fresh {run_id}: SSM online {} s after the request", requested.elapsed().as_secs());
    if os.is_windows() {
        let waited = builder::wait_desktop(ctx, machine)?;
        println!(
            "fresh {run_id}: desktop session of console-runner ready after {} s",
            waited.as_secs()
        );
    }
    let bucket = ctx.bucket();
    let bundle = format!("bundles/{run_id}.bundle");
    let mut log = fs::File::create(dir.join("log.txt"))?;
    let mut summary = String::new();
    for (n, job_steps) in jobs.iter().enumerate() {
        let job_id = format!("{run_id}-{}", n + 1);
        let names: Vec<&str> = job_steps.iter().map(|(s, _)| s.name).collect();
        println!("fresh {run_id}: job {job_id}: {}", names.join(", "));
        let job = FreshJob {
            run_id: &job_id,
            bucket: &bucket,
            region: &ctx.region,
            bundle: &bundle,
            steps: job_steps,
        };
        let script = if os.is_windows() {
            scripts::fresh::job(&job)
        } else {
            scripts::fresh::linux_job(&job)
        };
        let timeout_secs = u64::from(job.timeout_minutes()) * 60;
        let comment = format!("console remote fresh {job_id}");
        let started = Instant::now();
        let command = builder::send(
            ctx,
            machine,
            os,
            &script,
            timeout_secs + scripts::SSM_GRACE_SECS,
            &comment,
        )?;
        let outcome = builder::follow(ctx, machine, &command, &mut log)?;
        let (status, ssm_code) = match outcome {
            Outcome::Finished { status, code } => (status, code),
            Outcome::Lost(reason) => {
                bail!("machine {} lost during job {job_id}: {reason}", machine.id)
            }
            Outcome::Abandoned(reason) => bail!("job {job_id} abandoned: {reason}"),
        };
        let job_dir = dir.join(&job_id);
        fs::create_dir_all(&job_dir)?;
        let results = format!("s3://{bucket}/results/{job_id}/");
        let download: [&OsStr; 6] = [
            OsStr::new("s3"),
            OsStr::new("cp"),
            OsStr::new(&results),
            job_dir.as_os_str(),
            OsStr::new("--recursive"),
            OsStr::new("--only-show-errors"),
        ];
        let download = ctx.aws.json(download);
        if let Err(error) = download {
            eprintln!("warning: downloading the results of {job_id} failed: {error:#}");
        }
        let code = fs::read_to_string(job_dir.join("exit-code"))
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
            .unwrap_or(if ssm_code == 0 { 0 } else { ssm_code.max(1) });
        let step_lines = fs::read_to_string(job_dir.join("job.log")).unwrap_or_default();
        for line in
            step_lines.lines().filter(|l| l.starts_with("== step ") && l.contains(": exit "))
        {
            summary.push_str(line);
            summary.push('\n');
        }
        println!(
            "fresh {run_id}: job {job_id}: {status}, exit code {code}, {} s",
            started.elapsed().as_secs()
        );
        if code != 0 {
            return Ok((code, summary));
        }
    }
    Ok((0, summary))
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    fn machine() -> Builder {
        Builder {
            id: "i-1".into(),
            state: "running".into(),
            itype: "m7i.2xlarge".into(),
            zone: "z".into(),
            spot: true,
            os: Some(Os::Windows),
            purpose: "fresh-M0-24".into(),
            launched_at: 0,
            expires_at: Some(1),
            memory_gib: 32,
            image: "ami-base".into(),
            reusable: false,
            desktop: false,
            hardware: crate::remote::prices::Hardware::Standard,
        }
    }

    #[test]
    fn only_a_kept_fresh_machine_can_be_continued() {
        assert!(resumable(&machine(), &[], Os::Windows));
        let mut other = machine();
        other.purpose = "M0-23".into();
        assert!(!resumable(&other, &[], Os::Windows), "another work package's builder");
        let mut shared = machine();
        shared.reusable = true;
        assert!(!resumable(&shared, &[], Os::Windows), "a builder others may use");
        let mut linux = machine();
        linux.os = Some(Os::LinuxArm64);
        assert!(!resumable(&linux, &[], Os::Windows));
        assert!(
            resumable(&linux, &[], Os::LinuxArm64),
            "a kept Linux machine, for --os linux-arm64"
        );
        let mut stopped = machine();
        stopped.state = "stopping".into();
        assert!(!resumable(&stopped, &[], Os::Windows));
        // A builder booted from one of the project's images is not a fresh machine, whatever
        // its Purpose says.
        let own = ami::Image {
            id: "ami-base".into(),
            name: "console-windows".into(),
            os: Some(Os::Windows),
            kind: ami::ImageKind::Plain,
            created_at: 0,
            state: "available".into(),
            root_device: "/dev/sda1".into(),
            snapshots: vec![],
        };
        assert!(!resumable(&machine(), &[own], Os::Windows));
    }

    #[test]
    fn a_continued_machine_takes_no_system_step() {
        let all = steps::select(Os::Windows, None, None).unwrap();
        assert!(check_resume(Os::Windows, &all, false).is_ok());
        let error = check_resume(Os::Windows, &all, true).unwrap_err();
        assert!(error.contains("runs as SYSTEM") && error.contains("--from rustup"), "{error}");
        let user = steps::select(Os::Windows, Some("clone"), None).unwrap();
        assert!(check_resume(Os::Windows, &user, true).is_ok());
        let git = steps::select(Os::Windows, None, Some("git")).unwrap();
        assert!(check_resume(Os::Windows, &git, true).is_err());
        let linux = steps::select(Os::LinuxArm64, None, None).unwrap();
        let error = check_resume(Os::LinuxArm64, &linux, true).unwrap_err();
        assert!(error.contains("--from rustup"), "{error}");
    }

    #[test]
    fn options_parse_and_continuing_needs_a_first_step() {
        let ok =
            Cli::try_parse_from(["fresh", "--wp", "M0-24", "--until", "git", "--keep"]).unwrap();
        assert_eq!(ok.args.until.as_deref(), Some("git"));
        assert!(ok.args.keep && ok.args.instance.is_none());
        assert!(Cli::try_parse_from(["fresh", "--instance", "i-1"]).is_err());
        assert!(Cli::try_parse_from(["fresh", "--instance", "i-1", "--from", "vt"]).is_ok());
        assert_eq!(ok.args.os, Os::Windows, "Windows by default");
        let linux = Cli::try_parse_from(["fresh", "--os", "linux-arm64", "--wp", "M3-05"]).unwrap();
        assert_eq!(linux.args.os, Os::LinuxArm64);
    }

    #[test]
    fn a_fresh_machine_is_never_tagged_for_reuse() {
        let image = ami::Image {
            id: "ami-base".into(),
            name: "base".into(),
            os: None,
            kind: ami::ImageKind::Plain,
            created_at: 0,
            state: "available".into(),
            root_device: "/dev/sda1".into(),
            snapshots: vec![],
        };
        let launch = Launch {
            os: Os::Windows,
            gpui: true,
            image: &image,
            purpose: "fresh-check",
            lifetime_minutes: MAX_LIFETIME_MINUTES,
            reusable: false,
            desktop: true,
            spot: true,
            instance_type: None,
            scratch_gib: None,
            hardware: crate::remote::prices::Hardware::Standard,
            gpu_driver: None,
        };
        assert_eq!(builder::reuse_tag(&launch), "no");
    }
}
