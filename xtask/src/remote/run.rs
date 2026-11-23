//! `remote run --os <os> [--gpui] -- <cargo args>`: bundle `HEAD` → S3 → a builder (an idle
//! warm Windows builder, or a new one) → the job through SSM in a fresh clone →
//! its output streamed to the terminal → results in `target/remote/<run>/` → the process exits
//! with cargo's status.
//!
//! Only committed code travels: with uncommitted changes the run is refused unless
//! `--allow-dirty` (which still sends only `HEAD`). If the builder disappears during the run
//! (spot interruption), the run is retried once on a new instance; builds are idempotent.
//! Linux builders, and the builder of an `--as-system` run, serve one run and are terminated
//! after it; other Windows builders stay warm until their idle check or lifetime ends them, and
//! take one run at a time (the builder's lease).
//! The process exits with cargo's true status, read from the job's `exit-code` result file.
//!
//! `--desktop` runs the command in a desktop: on Windows the interactive desktop session of a
//! desktop builder (which only desktop runs use, one at a time), so that windows, input methods,
//! UI Automation, and screenshots work; on Linux an X server in memory (or with `--sway` a
//! headless sway) with AT-SPI and software Vulkan, which the job starts for the command. The job
//! saves screenshots of that desktop in `screenshots/` of the results. `--user-manager` gives the
//! Linux build user a systemd user manager for the run.
//!
//! `--wsl` runs on a Windows builder with nested virtualization from the `windows-wsl` image, and
//! the job imports a fresh WSL distribution for the build user first; `--bare-metal` runs it on
//! bare metal instead (explicit only, at most four hours of builder lifetime a day). `--gpu` runs
//! a Windows desktop run on an NVIDIA GPU builder. Bare-metal and GPU builders serve the run alone
//! and live only as long as it needs (see `scripts`, "WSL builders", "GPU builders").
//!
//! `--scratch-volume <GiB>` attaches a new, empty data volume to the run's own builder and
//! names the run's directory on it in `CONSOLE_SCRATCH_DIR` (see `scripts`, "Scratch volume").

use std::ffi::OsStr;
use std::fs;
use std::io::{Seek as _, Write as _};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};

use super::ami::{self, ImageKind};
use super::builder::{self, Builder, Launch, Outcome};
use super::lease::{self, Lease, S3Store};
use super::pins;
use super::prices::{self, Hardware};
use super::scripts::{self, Desktop, GpuDriver, Job};
use super::setup::Infra;
use super::tags;
use super::{Ctx, Os, clock};

/// Arguments for `cargo xtask remote run`.
#[derive(clap::Args, Debug)]
pub struct Args {
    /// OS of the builder.
    #[arg(long, value_enum)]
    os: Os,
    /// Apply the Windows GPUI memory floor (32 GiB).
    #[arg(long)]
    gpui: bool,
    /// Run as SYSTEM (Windows) or root (Linux) instead of the builder's standard user. Only for
    /// image or setup steps; tests and builds run as the standard user.
    #[arg(long, conflicts_with = "desktop")]
    as_system: bool,
    /// Run in a desktop (GUI tests: windows, input methods, accessibility). Windows: the
    /// standard user's interactive session on a desktop builder (UI Automation); applies the
    /// GPUI memory floor. Linux: an X server in memory (Xvfb), or a headless sway with
    /// `--sway`, in a D-Bus session with AT-SPI, rendered by Mesa's software Vulkan. Results
    /// include screenshots of the desktop (`screenshots/`).
    #[arg(long)]
    desktop: bool,
    /// Linux, with `--desktop`: a headless sway (Wayland) instead of the X server.
    #[arg(long, requires = "desktop")]
    sway: bool,
    /// Linux: the build user gets a systemd user manager for the run (`loginctl
    /// enable-linger`), and the command its runtime directory and session bus (user units).
    #[arg(long, conflicts_with = "as_system")]
    user_manager: bool,
    /// Windows: WSL2. A builder with nested virtualization from the `windows-wsl` image; the
    /// job imports a fresh Ubuntu 24.04 for the build user (`CONSOLE_WSL_DISTRO`) before the
    /// command.
    #[arg(long, conflicts_with = "as_system")]
    wsl: bool,
    /// With `--wsl`: a bare-metal builder (`c7i`/`m7i.metal-24xl`, about $5 an hour on spot and
    /// $8–9 on demand) instead of nested virtualization; never chosen otherwise, at most four
    /// hours of builder lifetime a day, and the builder serves this run alone.
    #[arg(long, requires = "wsl")]
    bare_metal: bool,
    /// Windows, with `--desktop`: a builder with an NVIDIA GPU (about $0.45 an hour on spot,
    /// $1.17 on demand for g4dn.2xlarge), whose user data installs the pinned NVIDIA driver;
    /// never chosen otherwise, and the builder serves this run alone.
    #[arg(long, requires = "desktop", conflicts_with = "wsl")]
    gpu: bool,
    /// Run although the checkout has uncommitted changes (only `HEAD` is sent).
    #[arg(long)]
    allow_dirty: bool,
    /// Command timeout in minutes.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(5..=150))]
    timeout: u32,
    /// `Purpose` tag for a newly launched builder (a work-package ID); default `builder`.
    #[arg(long, value_name = "WP")]
    wp: Option<String>,
    /// Run `cargo-nextest` directly instead of `cargo`: the arguments after `--` are those of
    /// `cargo-nextest` and start with `nextest` (`-- nextest run -p console-host`). The test
    /// processes are then children of nextest, outside the kill-on-close job that `cargo` puts
    /// around everything it starts on Windows, so tests of detached processes run for real.
    /// Linux runs the same way, for parity.
    #[arg(long)]
    direct_nextest: bool,
    /// With `--direct-nextest`: one `cargo` command to run first, as a single string split at
    /// whitespace (for example `--prepare "xtask vt"`, which on a builder finds the image's
    /// libghostty-vt and builds nothing). The run ends with its status if it fails. The timeout
    /// bounds both commands together.
    #[arg(
        long,
        value_name = "CARGO ARGS",
        requires = "direct_nextest",
        allow_hyphen_values = true
    )]
    prepare: Option<String>,
    /// The builder serves this run alone and is terminated after it, also on Windows, where
    /// builders are otherwise reused: nothing else runs on it while the command measures.
    #[arg(long, conflicts_with = "desktop")]
    exclusive: bool,
    /// Launch exactly this instance type, never another (the reference builder of
    /// `cargo xtask bench`; one of `remote prices`' candidates for the OS). Needs
    /// `--exclusive`: a shared builder is never a reference.
    #[arg(long, value_name = "TYPE", requires = "exclusive")]
    instance_type: Option<String>,
    /// Attach a new, empty gp3 volume of this many GiB at launch, format and mount it, and name
    /// the run's directory on it in `CONSOLE_SCRATCH_DIR` (Windows `S:\<run>`, Linux
    /// `/mnt/console-scratch/<run>`). Unlike the root volume it is not restored lazily from a
    /// snapshot, so its first writes are not slow. Deleted with the builder, which serves this
    /// run alone (`--exclusive` on Windows).
    #[arg(
        long,
        value_name = "GIB",
        value_parser = clap::value_parser!(u32).range(1..=i64::from(scripts::MAX_SCRATCH_GIB))
    )]
    scratch_volume: Option<u32>,
    /// Arguments of `cargo` (or of `cargo-nextest`) on the builder, after `--`.
    #[arg(last = true, required = true, value_name = "CARGO ARGS")]
    cargo_args: Vec<String>,
}

impl Args {
    /// The program of the run's command.
    fn program(&self) -> scripts::Program {
        if self.direct_nextest { scripts::Program::Nextest } else { scripts::Program::Cargo }
    }

    /// The words of the `cargo` command run first (empty: none).
    fn prepare_args(&self) -> Vec<String> {
        self.prepare.as_deref().unwrap_or_default().split_whitespace().map(String::from).collect()
    }

    /// What the run's builder needs beyond its OS.
    fn hardware(&self) -> Hardware {
        if self.bare_metal {
            Hardware::Metal
        } else if self.wsl {
            Hardware::Nested
        } else if self.gpu {
            Hardware::Gpu
        } else {
            Hardware::Standard
        }
    }

    /// The image the run's builder boots: the `windows-wsl` image for `--wsl`.
    fn image_kind(&self) -> ImageKind {
        if self.wsl { ImageKind::Wsl } else { ImageKind::Plain }
    }

    /// The desktop the command runs in, if any.
    fn desktop_kind(&self) -> Option<Desktop> {
        match (self.desktop, self.os.is_windows(), self.sway) {
            (false, _, _) => None,
            (true, true, _) => Some(Desktop::Windows),
            (true, false, false) => Some(Desktop::X11),
            (true, false, true) => Some(Desktop::Sway),
        }
    }

    /// The lifetime of a new builder in minutes: the longest for a standard builder (a warm
    /// Windows builder may take later runs); for a bare-metal or GPU builder, which serves this
    /// run alone and costs several times as much, only what the run can need (its timeout, a
    /// GPU desktop's driver and restart, the results) — also what the launch is charged against
    /// its hardware's daily cap.
    fn lifetime_minutes(&self) -> u32 {
        if self.hardware().costly() {
            (self.timeout + COSTLY_MARGIN_MINUTES).min(scripts::MAX_LIFETIME_MINUTES)
        } else {
            scripts::MAX_LIFETIME_MINUTES
        }
    }

    /// Checks the arguments of both commands (see [`scripts::check_args`]); a direct nextest run
    /// starts with `nextest`, the subcommand name `cargo-nextest` expects.
    fn check(&self) -> Result<(), String> {
        if self.sway && self.os.is_windows() {
            return Err("--sway needs --os linux-arm64 or linux-x64".into());
        }
        if self.user_manager && self.os.is_windows() {
            return Err("--user-manager needs --os linux-arm64 or linux-x64".into());
        }
        if (self.wsl || self.gpu) && !self.os.is_windows() {
            return Err("--wsl and --gpu need --os windows".into());
        }
        if self.scratch_volume.is_some() && !exclusive(self) {
            // The volume is attached when the builder is launched, and the job formats it.
            return Err("--scratch-volume needs a builder of the run's own: add --exclusive".into());
        }
        let candidates = prices::candidates_for(self.os, self.hardware());
        if let Some(itype) = &self.instance_type
            && !candidates.contains(&itype.as_str())
        {
            return Err(format!(
                "--instance-type {itype}: not a candidate for {} {} ({})",
                self.os.name(),
                self.hardware().name(),
                candidates.join(", ")
            ));
        }
        scripts::check_args(self.os, &self.cargo_args)?;
        if self.direct_nextest && self.cargo_args.first().map(String::as_str) != Some("nextest") {
            return Err("with --direct-nextest the arguments start with `nextest`".into());
        }
        let prepare = self.prepare_args();
        if self.prepare.is_some() {
            scripts::check_args(self.os, &prepare)
                .map_err(|error| format!("--prepare: {error}"))?;
        }
        Ok(())
    }

    /// The GPUI memory floor applies with `--gpui` and to every desktop run.
    fn gpui_floor(&self) -> bool {
        self.gpui || self.desktop
    }
}

/// A bare-metal or GPU builder lives this much longer than its run's timeout: what the client
/// allows its setup (up to 20 minutes until SSM is online, then up to 15 for a GPU desktop's
/// driver, restart, and logon), SSM's grace after the timeout (5), and the results' upload.
const COSTLY_MARGIN_MINUTES: u32 = 50;

fn git(root: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git").current_dir(root).args(args).output().context("git")?;
    if !output.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// True when the checkout has uncommitted changes (which never travel to a builder).
pub fn is_dirty(ctx: &Ctx) -> anyhow::Result<bool> {
    Ok(!git(&ctx.root, &["status", "--porcelain"])?.trim().is_empty())
}

/// The short commit ID of `HEAD`.
pub fn head(ctx: &Ctx) -> anyhow::Result<String> {
    Ok(git(&ctx.root, &["rev-parse", "--short", "HEAD"])?.trim().to_string())
}

/// Bundles `HEAD` into `dir` and uploads it as `bundles/<id>.bundle`; returns the object key
/// and the bundle's size in bytes. The local bundle is deleted afterwards.
pub fn upload_bundle(ctx: &Ctx, id: &str, dir: &Path) -> anyhow::Result<(String, u64)> {
    let bundle = dir.join("src.bundle");
    let status = Command::new("git")
        .current_dir(&ctx.root)
        .args(["bundle", "create", "-q"])
        .arg(&bundle)
        .arg("HEAD")
        .status()?;
    if !status.success() {
        bail!("git bundle create failed");
    }
    let size = fs::metadata(&bundle)?.len();
    let key = format!("bundles/{id}.bundle");
    let url = format!("s3://{}/{key}", ctx.bucket());
    let upload: [&OsStr; 5] = [
        OsStr::new("s3"),
        OsStr::new("cp"),
        bundle.as_os_str(),
        OsStr::new(&url),
        OsStr::new("--only-show-errors"),
    ];
    ctx.aws.json(upload)?;
    fs::remove_file(&bundle)?;
    Ok((key, size))
}

/// Runs `cargo xtask remote run`; returns the exit code for the process.
pub fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    args.check().map_err(anyhow::Error::msg)?;
    let purpose = args.wp.clone().unwrap_or_else(|| "builder".to_string());
    if !tags::valid_purpose(&purpose) {
        bail!("--wp: letters, digits, and '-' only");
    }
    if is_dirty(ctx)? {
        if !args.allow_dirty {
            bail!("the checkout has uncommitted changes; commit them, or pass --allow-dirty");
        }
        eprintln!("warning: uncommitted changes are not sent; the builder gets HEAD only");
    }
    let head = head(ctx)?;
    let run_id = clock::new_id();
    let dir = ctx.root.join("target").join("remote").join(&run_id);
    fs::create_dir_all(&dir)?;
    let prepare = match &args.prepare {
        Some(prepare) => format!("cargo {prepare}, then "),
        None => String::new(),
    };
    let hardware = match args.hardware() {
        Hardware::Standard => String::new(),
        other => format!(" {}", other.name()),
    };
    println!(
        "run {run_id}: {}{}{}{}{} at {head}: {prepare}{} {}",
        args.os.name(),
        args.desktop_kind().map(|d| format!(" desktop ({})", d.name())).unwrap_or_default(),
        if args.user_manager { " user-manager" } else { "" },
        if args.wsl { " wsl" } else { "" },
        hardware,
        args.program().name(),
        args.cargo_args.join(" ")
    );

    let infra = Infra::lookup(ctx)?;
    let kind = args.image_kind();
    let image = ami::current_of(ctx, args.os, kind)?.with_context(|| {
        let wsl = if kind == ImageKind::Wsl { " --wsl" } else { "" };
        format!(
            "no {} image; run `cargo xtask remote ami build --os {}{wsl}`",
            kind.label(args.os),
            args.os.name()
        )
    })?;
    // A GPU builder's driver: AWS's pinned object version, copied into this farm's bucket.
    let driver_url = if args.gpu { Some(stage_gpu_driver(ctx)?) } else { None };
    let driver = driver_url.as_deref().map(|url| GpuDriver {
        url,
        region: &ctx.region,
        size: pins::NVIDIA_GRID.size,
        sha256: pins::NVIDIA_GRID.sha256,
    });

    let (_, size) = upload_bundle(ctx, &run_id, &dir)?;
    println!("run {run_id}: bundle of HEAD uploaded ({} KiB)", size / 1024);

    let store = S3Store::new(&ctx.aws, ctx.bucket());
    let mut log = fs::File::create(dir.join("log.txt"))?;
    let timeout_secs = u64::from(args.timeout) * 60;
    let ttl = timeout_secs + lease::TTL_MARGIN_SECS;
    let started = Instant::now();
    let mut result = None;
    for attempt in 1..=2 {
        let (builder, held, ready) = acquire(
            ctx,
            &infra,
            &image,
            &args,
            &purpose,
            &run_id,
            &store,
            ttl,
            attempt == 1,
            driver.as_ref(),
        )?;
        log.flush()?;
        let attempt_from = log.stream_position()?;
        let outcome = execute(ctx, &args, &builder, &run_id, timeout_secs, &mut log);
        // A job whose spot builder AWS reclaims says so (the shutdown ends its build); SSM may
        // still deliver the job's own failure before the instance is gone. Such a run is
        // retried like one whose builder vanished, and the builder takes no later run.
        let outcome = match outcome {
            Ok((Outcome::Finished { status, code }, secs)) if status != "Success" => {
                match lost_in(&mut log, &dir.join("log.txt"), attempt_from) {
                    Some(reason) => {
                        if let Err(error) = builder::retire(ctx, &builder.id) {
                            eprintln!("warning: retiring {} failed: {error:#}", builder.id);
                        }
                        Ok((Outcome::Lost(reason), secs))
                    }
                    None => Ok((Outcome::Finished { status, code }, secs)),
                }
            }
            other => other,
        };
        // The lease goes back only when the command is known to be over; otherwise it expires
        // by itself, so no other run can take the builder while the command may still run.
        if outcome.as_ref().is_ok_and(|(o, _)| o.releases_lease())
            && let Err(error) = lease::release(&store, &held)
        {
            eprintln!("warning: releasing the lease on {} failed: {error:#}", builder.id);
        }
        if exclusive(&args) {
            match builder::terminate(ctx, std::slice::from_ref(&builder.id)) {
                Ok(()) => println!("builder: terminated {}", builder.id),
                Err(error) => eprintln!(
                    "warning: terminating {} failed: {error:#}; it powers itself off when idle, \
                     or run `cargo xtask remote sweep`",
                    builder.id
                ),
            }
        }
        let (outcome, command_secs) = outcome?;
        match outcome {
            Outcome::Finished { status, code } => {
                result = Some((status, code, builder, ready, command_secs));
                break;
            }
            Outcome::Lost(reason) if attempt == 1 => {
                println!("builder {} lost ({reason}); retrying once on a new instance", builder.id);
            }
            Outcome::Lost(reason) => bail!("builder {} lost again ({reason})", builder.id),
            Outcome::Abandoned(reason) => {
                bail!("run abandoned on {} ({reason}); its lease expires by itself", builder.id)
            }
        }
    }
    let Some((status, code, builder, ready, command_secs)) = result else {
        bail!("no attempt finished");
    };
    // A builder whose disk is nearly full takes no later run (it frees no space of its own).
    log.flush()?;
    if !exclusive(&args)
        && fs::read_to_string(dir.join("log.txt")).is_ok_and(|text| builder::reports_full(&text))
    {
        match builder::retire(ctx, &builder.id) {
            Ok(()) => println!("builder: {} retired (its disk is nearly full)", builder.id),
            Err(error) => eprintln!("warning: retiring {} failed: {error:#}", builder.id),
        }
    }

    let results = format!("s3://{}/results/{run_id}/", ctx.bucket());
    let download: [&OsStr; 6] = [
        OsStr::new("s3"),
        OsStr::new("cp"),
        OsStr::new(&results),
        dir.as_os_str(),
        OsStr::new("--recursive"),
        OsStr::new("--only-show-errors"),
    ];
    ctx.aws.json(download)?;
    let code = true_code(fs::read_to_string(dir.join("exit-code")).ok().as_deref(), code);
    let builder_line = match ready {
        Some(ready) => format!(
            "{} {} {} launched, SSM ready {} s after the launch request",
            builder.id,
            builder.itype,
            if builder.spot { "spot" } else { "on-demand" },
            ready.as_secs()
        ),
        None => format!("{} {} reused (warm)", builder.id, builder.itype),
    };
    let junit = dir.join("nextest").join("ci").join("junit.xml");
    let junit_default = dir.join("nextest").join("default").join("junit.xml");
    let junit = [junit, junit_default].into_iter().find(|p| p.is_file());
    let screenshots = dir.join("screenshots");
    let shots = fs::read_dir(&screenshots).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .filter(|e| e.path().extension() == Some("png".as_ref()))
            .count()
    });
    let summary = format!(
        "run {run_id}: {status}, exit code {code}\n\
         builder: {builder_line}\n\
         command: {command_secs} s (whole run {} s)\n\
         results: {}{}{}\n",
        started.elapsed().as_secs(),
        dir.display(),
        junit.map(|p| format!("\njunit: {}", p.display())).unwrap_or_default(),
        if args.desktop {
            format!("\nscreenshots: {shots} in {}", screenshots.display())
        } else {
            String::new()
        }
    );
    print!("{summary}");
    fs::write(dir.join("summary.txt"), &summary)?;
    log.flush()?;
    Ok(code)
}

/// The spot interruption an attempt's output (from `from` in the run log) reports, if any.
fn lost_in(log: &mut fs::File, path: &Path, from: u64) -> Option<String> {
    log.flush().ok()?;
    let bytes = fs::read(path).ok()?;
    let attempt = bytes.get(usize::try_from(from).ok()?..)?;
    builder::reports_lost(&String::from_utf8_lossy(attempt))
}

/// The run's exit code: the job's `exit-code` result file (it holds cargo's true status, which
/// SSM may only see remapped: 194 and 3010 would make SSM reboot the builder), else SSM's
/// response code; -1 (the script did not run to an end, for example a timeout) becomes 1.
pub fn true_code(exit_code_file: Option<&str>, ssm_code: i32) -> i32 {
    match exit_code_file.and_then(|text| text.trim().parse::<i32>().ok()) {
        Some(code) => code,
        None if ssm_code == -1 => 1,
        None => ssm_code,
    }
}

/// SSM's execution timeout for a command timeout of `command_secs`: a few minutes longer, so
/// the job's own cleanup (which unregisters the Windows task) runs after the command's limit
/// (the Linux `timeout` wrapper, the Windows task's time limit) has stopped the command.
fn ssm_timeout_secs(command_secs: u64) -> u64 {
    command_secs + scripts::SSM_GRACE_SECS
}

/// A builder that serves this run alone and is terminated after it: every Linux builder, and
/// the builder of an `--as-system` run (a SYSTEM run can change what later runs execute, so no
/// later run uses its builder), of an `--exclusive` run, and of a bare-metal or GPU run (they
/// cost several times a standard builder, so none is kept warm).
fn exclusive(args: &Args) -> bool {
    !args.os.reuses_builders() || args.as_system || args.exclusive || args.hardware().costly()
}

/// The bucket's copy of the GPU builders' NVIDIA driver ([`pins::NVIDIA_GRID`]), as an
/// `s3://` URL: `bundles/nvidia/<version>/<file>` (`bundles/` is readable by builders and
/// written only by clients; it expires after three days). A copy is used only when S3 reports
/// the pinned SHA-256 and size for it; otherwise the pinned object version of AWS's driver
/// bucket is copied there (server side, only while it is still that version's ETag, with S3
/// computing the copy's SHA-256), and the copy's SHA-256 is checked against the pin.
fn stage_gpu_driver(ctx: &Ctx) -> anyhow::Result<String> {
    let pin = pins::NVIDIA_GRID;
    let bucket = ctx.bucket();
    let key = gpu_driver_key(&pin);
    let url = format!("s3://{bucket}/{key}");
    let head = || {
        ctx.aws
            .json([
                "s3api",
                "head-object",
                "--bucket",
                &bucket,
                "--key",
                &key,
                "--checksum-mode",
                "ENABLED",
            ])
            .ok()
    };
    if head().is_some_and(|head| staged_as_pinned(&head, &pin)) {
        println!("gpu: driver {} in the bucket already (sha256 checked)", pin.file_name());
        return Ok(url);
    }
    println!("gpu: copying the driver {} into the bucket", pin.file_name());
    let source = format!("{}/{}?versionId={}", pin.bucket, pin.key, pin.version_id);
    let etag = format!("\"{}\"", pin.etag);
    ctx.aws.json([
        "s3api",
        "copy-object",
        "--copy-source",
        &source,
        "--copy-source-if-match",
        &etag,
        "--checksum-algorithm",
        "SHA256",
        "--bucket",
        &bucket,
        "--key",
        &key,
    ])?;
    match head() {
        Some(head) if staged_as_pinned(&head, &pin) => Ok(url),
        other => bail!(
            "the bucket's copy of {} does not have the pinned SHA-256 and size: {other:?}",
            pin.file_name()
        ),
    }
}

/// Whether S3's `head-object` (with checksums) of a copy reports the pin's size and the pin's
/// SHA-256 of the whole object (S3 gives it in Base64).
fn staged_as_pinned(head: &serde_json::Value, pin: &pins::S3Object) -> bool {
    let size = head.get("ContentLength").and_then(serde_json::Value::as_u64);
    let sha256 = head.get("ChecksumSHA256").and_then(serde_json::Value::as_str);
    size == Some(pin.size)
        && sha256.is_some_and(|sha| hex_to_base64(pin.sha256) == Some(sha.into()))
}

/// Standard Base64 (with padding) of the bytes a hex string spells; `None` for odd length or a
/// character that is not hex.
fn hex_to_base64(hex: &str) -> Option<String> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
        .collect();
    let bytes = bytes?;
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let word = chunk.iter().fold(0_u32, |word, byte| (word << 8) | u32::from(*byte))
            << (8 * (3 - chunk.len()));
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(char::from(ALPHABET[((word >> (18 - 6 * index)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    Some(out)
}

/// The key of the bucket's copy of a pinned driver.
fn gpu_driver_key(pin: &pins::S3Object) -> String {
    format!("bundles/nvidia/{}/{}", pin.version_id, pin.file_name())
}

/// A builder with a held lease; `Some(boot-to-ready)` when it was launched for this run.
#[allow(clippy::too_many_arguments)]
fn acquire(
    ctx: &Ctx,
    infra: &Infra,
    image: &ami::Image,
    args: &Args,
    purpose: &str,
    run_id: &str,
    store: &S3Store<'_>,
    ttl: u64,
    allow_reuse: bool,
    gpu_driver: Option<&GpuDriver<'_>>,
) -> anyhow::Result<(Builder, Lease, Option<Duration>)> {
    let os = args.os;
    let hardware = args.hardware();
    // A Windows desktop is a builder of its own kind (auto-logon); a Linux run makes its
    // desktop in its job, on a builder of its own.
    let windows_desktop = args.desktop && os.is_windows();
    if !exclusive(args) && allow_reuse {
        let floor = prices::memory_floor_gib(os, args.gpui_floor(), 0);
        let running = builder::list(ctx, "running")?;
        let now = clock::now();
        let warm =
            builder::warm(&running, os, windows_desktop, hardware, &image.id, floor, now, ttl);
        for candidate in warm {
            if let Some(held) = lease::acquire(store, &candidate.id, run_id, clock::now(), ttl)? {
                println!("builder: reusing {} ({})", candidate.id, candidate.itype);
                return Ok((candidate, held, None));
            }
        }
    }
    let launch = Launch {
        os,
        gpui: args.gpui_floor(),
        image,
        purpose,
        lifetime_minutes: args.lifetime_minutes(),
        reusable: !exclusive(args),
        desktop: windows_desktop,
        spot: true,
        instance_type: args.instance_type.as_deref(),
        scratch_gib: args.scratch_volume,
        hardware,
        gpu_driver,
    };
    let requested = Instant::now();
    let new = builder::launch(ctx, infra, &launch)?;
    let held = match lease::acquire(store, &new.id, run_id, clock::now(), ttl) {
        Ok(Some(held)) => held,
        other => {
            terminate_after_failure(ctx, &new.id);
            bail!("no lease on the new builder {}: {other:?}", new.id);
        }
    };
    let ready = builder::wait_online(ctx, &new.id, Duration::from_secs(20 * 60)).and_then(|_| {
        if windows_desktop {
            let waited = builder::wait_desktop(ctx, &new)?;
            println!("builder: desktop session of {} ready after {} s", new.id, waited.as_secs());
        }
        Ok(())
    });
    match ready {
        Ok(()) => Ok((new, held, Some(requested.elapsed()))),
        Err(error) => {
            if let Err(release) = lease::release(store, &held) {
                eprintln!("warning: releasing the lease on {} failed: {release:#}", new.id);
            }
            terminate_after_failure(ctx, &new.id);
            Err(error)
        }
    }
}

/// Best-effort termination of a builder this run launched and cannot use.
fn terminate_after_failure(ctx: &Ctx, id: &str) {
    if let Err(error) = builder::terminate(ctx, &[id.to_string()]) {
        eprintln!(
            "warning: terminating {id} failed: {error:#}; it powers itself off when idle, or \
             run `cargo xtask remote sweep`"
        );
    }
}

/// Sends the job and follows it; returns the outcome and the command's duration in seconds.
fn execute(
    ctx: &Ctx,
    args: &Args,
    builder: &Builder,
    run_id: &str,
    timeout_secs: u64,
    log: &mut fs::File,
) -> anyhow::Result<(Outcome, u64)> {
    builder::wait_online(ctx, &builder.id, Duration::from_secs(5 * 60))?;
    let bucket = ctx.bucket();
    let prepare = args.prepare_args();
    let script = scripts::job(&Job {
        os: args.os,
        run_id,
        bucket: &bucket,
        region: &ctx.region,
        program: args.program(),
        cargo_args: &args.cargo_args,
        prepare: &prepare,
        as_system: args.as_system,
        desktop: args.desktop_kind(),
        user_manager: args.user_manager,
        wsl: args.wsl,
        timeout_minutes: args.timeout,
        scratch_gib: args.scratch_volume,
    });
    let started = Instant::now();
    let comment = format!("console remote run {run_id}");
    let command =
        builder::send(ctx, builder, args.os, &script, ssm_timeout_secs(timeout_secs), &comment)?;
    let outcome = builder::follow(ctx, builder, &command, log)?;
    Ok((outcome, started.elapsed().as_secs()))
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

    #[test]
    fn a_reference_builder_is_exclusive_and_one_of_the_candidates() {
        let parse = |extra: &[&str]| {
            let mut words = vec!["run", "--os", "windows"];
            words.extend_from_slice(extra);
            words.extend_from_slice(&["--", "bench"]);
            Cli::try_parse_from(words).map(|cli| cli.args)
        };
        // Windows builders are shared unless the run asks for its own.
        assert!(!exclusive(&parse(&[]).unwrap()));
        let reference = parse(&["--exclusive", "--instance-type", "c7i.2xlarge"]).unwrap();
        assert!(exclusive(&reference));
        assert!(reference.check().is_ok());
        assert_eq!(reference.instance_type.as_deref(), Some("c7i.2xlarge"));
        // A type needs --exclusive, and must be a candidate of the OS: no arbitrary
        // (expensive) types.
        assert!(parse(&["--instance-type", "c7i.2xlarge"]).is_err());
        // A desktop builder is reusable, so a desktop run cannot be exclusive.
        assert!(parse(&["--exclusive", "--desktop"]).is_err());
        let other = parse(&["--exclusive", "--instance-type", "c7g.4xlarge"]).unwrap();
        assert!(other.check().is_err());
        let huge = parse(&["--exclusive", "--instance-type", "c7i.48xlarge"]).unwrap();
        assert!(huge.check().is_err());
    }

    /// The scratch volume is attached at launch, so it needs a builder of the run's own: every
    /// Linux builder, a Windows one with `--exclusive`; its size is bounded.
    #[test]
    fn a_scratch_volume_needs_a_builder_of_the_runs_own_and_is_bounded() {
        let parse = |os: &str, extra: &[&str]| {
            let mut words = vec!["run", "--os", os];
            words.extend_from_slice(extra);
            words.extend_from_slice(&["--", "nextest", "run"]);
            Cli::try_parse_from(words).map(|cli| cli.args)
        };
        let windows = parse("windows", &["--exclusive", "--scratch-volume", "20"]).unwrap();
        assert_eq!(windows.scratch_volume, Some(20));
        assert_eq!(windows.check(), Ok(()));
        let shared = parse("windows", &["--scratch-volume", "20"]).unwrap();
        assert!(shared.check().unwrap_err().contains("--exclusive"));
        let linux = parse("linux-arm64", &["--scratch-volume", "8"]).unwrap();
        assert_eq!(linux.check(), Ok(()), "a Linux builder is the run's own");
        assert!(parse("linux-arm64", &["--scratch-volume", "0"]).is_err());
        assert!(parse("linux-arm64", &["--scratch-volume", "201"]).is_err());
        assert_eq!(parse("linux-arm64", &[]).unwrap().scratch_volume, None);
    }

    #[test]
    fn cargo_arguments_come_after_the_separator_verbatim() {
        let cli = Cli::try_parse_from([
            "run",
            "--os",
            "linux-arm64",
            "--",
            "nextest",
            "run",
            "-p",
            "console-domain",
            "--no-fail-fast",
        ])
        .unwrap();
        assert_eq!(cli.args.os, Os::LinuxArm64);
        assert_eq!(
            cli.args.cargo_args,
            ["nextest", "run", "-p", "console-domain", "--no-fail-fast"]
        );
        assert_eq!(cli.args.timeout, 60);
        assert!(!cli.args.as_system && !cli.args.allow_dirty && !cli.args.gpui);
    }

    #[test]
    fn options_are_parsed_and_bounded() {
        let cli = Cli::try_parse_from([
            "run",
            "--os",
            "windows",
            "--gpui",
            "--as-system",
            "--timeout",
            "90",
            "--wp",
            "M1-02",
            "--",
            "check",
        ])
        .unwrap();
        assert_eq!(cli.args.os, Os::Windows);
        assert!(cli.args.gpui && cli.args.as_system);
        assert_eq!(cli.args.timeout, 90);
        assert_eq!(cli.args.wp.as_deref(), Some("M1-02"));
        assert!(Cli::try_parse_from(["run", "--os", "windows"]).is_err(), "cargo args required");
        assert!(Cli::try_parse_from(["run", "--os", "macos", "--", "check"]).is_err());
        assert!(
            Cli::try_parse_from(["run", "--os", "windows", "--timeout", "500", "--", "x"]).is_err()
        );
    }

    #[test]
    fn direct_nextest_runs_cargo_nextest_after_an_optional_cargo_command() {
        let parse = |argv: &[&str]| Cli::try_parse_from(argv).map(|cli| cli.args);
        let plain = parse(&["run", "--os", "windows", "--", "nextest", "run"]).unwrap();
        assert_eq!(plain.program(), scripts::Program::Cargo);
        assert!(plain.prepare_args().is_empty());
        let direct = parse(&[
            "run",
            "--os",
            "windows",
            "--direct-nextest",
            "--prepare",
            "xtask vt  --target x",
            "--",
            "nextest",
            "run",
            "-p",
            "console-host",
        ])
        .unwrap();
        assert_eq!(direct.program(), scripts::Program::Nextest);
        assert_eq!(direct.prepare_args(), ["xtask", "vt", "--target", "x"]);
        assert_eq!(direct.check(), Ok(()));
        // The arguments are those of cargo-nextest, which expects its subcommand name first.
        let bare = parse(&["run", "--os", "linux-arm64", "--direct-nextest", "--", "run"]).unwrap();
        assert!(bare.check().is_err());
        // A command before nextest exists only with --direct-nextest, and is checked too.
        assert!(
            parse(&["run", "--os", "windows", "--prepare", "xtask vt", "--", "check"]).is_err()
        );
        let quoted = parse(&[
            "run",
            "--os",
            "windows",
            "--direct-nextest",
            "--prepare",
            "xtask \"vt\"",
            "--",
            "nextest",
            "run",
        ])
        .unwrap();
        assert!(quoted.check().unwrap_err().starts_with("--prepare:"));
    }

    #[test]
    fn desktop_runs_are_one_per_builder_and_never_system() {
        let parse = |argv: &[&str]| Cli::try_parse_from(argv).map(|cli| cli.args);
        let desktop = parse(&["run", "--os", "windows", "--desktop", "--", "test"]).unwrap();
        assert_eq!(desktop.check(), Ok(()));
        assert!(desktop.gpui_floor());
        assert_eq!(desktop.desktop_kind(), Some(Desktop::Windows));
        assert!(!exclusive(&desktop), "desktop builders are kept warm for desktop runs");
        let plain = parse(&["run", "--os", "windows", "--", "test"]).unwrap();
        assert!(!plain.gpui_floor());
        assert_eq!(plain.desktop_kind(), None);
        assert!(
            parse(&["run", "--os", "windows", "--desktop", "--as-system", "--", "x"]).is_err(),
            "a desktop run is always the standard user's"
        );
    }

    #[test]
    fn a_linux_desktop_is_x11_or_sway_and_the_user_manager_is_linux_only() {
        let parse = |argv: &[&str]| Cli::try_parse_from(argv).map(|cli| cli.args);
        let x11 = parse(&["run", "--os", "linux-arm64", "--desktop", "--", "test"]).unwrap();
        assert_eq!(x11.check(), Ok(()));
        assert_eq!(x11.desktop_kind(), Some(Desktop::X11));
        assert!(exclusive(&x11), "a Linux builder serves one run");
        let sway =
            parse(&["run", "--os", "linux-x64", "--desktop", "--sway", "--", "test"]).unwrap();
        assert_eq!(sway.desktop_kind(), Some(Desktop::Sway));
        assert!(
            parse(&["run", "--os", "linux-arm64", "--sway", "--", "x"]).is_err(),
            "needs --desktop"
        );
        let windows_sway =
            parse(&["run", "--os", "windows", "--desktop", "--sway", "--", "x"]).unwrap();
        assert!(windows_sway.check().unwrap_err().contains("--sway"));
        let manager =
            parse(&["run", "--os", "linux-arm64", "--user-manager", "--", "test"]).unwrap();
        assert_eq!(manager.check(), Ok(()));
        let windows = parse(&["run", "--os", "windows", "--user-manager", "--", "x"]).unwrap();
        assert!(windows.check().unwrap_err().contains("--user-manager"));
        assert!(
            parse(&["run", "--os", "linux-arm64", "--user-manager", "--as-system", "--", "x"])
                .is_err(),
            "the user manager is the build user's"
        );
    }

    #[test]
    fn wsl_runs_take_the_wsl_image_on_nested_virtualization_or_bare_metal_when_asked() {
        let parse = |argv: &[&str]| Cli::try_parse_from(argv).map(|cli| cli.args);
        let wsl = parse(&["run", "--os", "windows", "--wsl", "--", "test"]).unwrap();
        assert_eq!(wsl.check(), Ok(()));
        assert_eq!(wsl.hardware(), Hardware::Nested);
        assert_eq!(wsl.image_kind(), ImageKind::Wsl);
        assert!(!exclusive(&wsl), "nested builders are kept warm for WSL runs");
        assert_eq!(wsl.lifetime_minutes(), scripts::MAX_LIFETIME_MINUTES);
        let desktop = parse(&["run", "--os", "windows", "--wsl", "--desktop", "--", "t"]).unwrap();
        assert_eq!(desktop.check(), Ok(()));
        let linux = parse(&["run", "--os", "linux-arm64", "--wsl", "--", "test"]).unwrap();
        assert!(linux.check().unwrap_err().contains("--os windows"));
        assert!(parse(&["run", "--os", "windows", "--wsl", "--as-system", "--", "x"]).is_err());
        // Bare metal only when asked for, only for WSL, a builder of the run's own, and only
        // as long as the run needs (that lifetime counts against the daily cap).
        assert!(parse(&["run", "--os", "windows", "--bare-metal", "--", "x"]).is_err());
        let metal = parse(&[
            "run",
            "--os",
            "windows",
            "--wsl",
            "--bare-metal",
            "--timeout",
            "45",
            "--",
            "t",
        ])
        .unwrap();
        assert_eq!(metal.check(), Ok(()));
        assert_eq!(metal.hardware(), Hardware::Metal);
        assert_eq!(metal.image_kind(), ImageKind::Wsl);
        assert!(exclusive(&metal));
        assert_eq!(metal.lifetime_minutes(), 95);
        // A reference type must be a candidate of the run's hardware.
        let nested_type = parse(&[
            "run",
            "--os",
            "windows",
            "--wsl",
            "--exclusive",
            "--instance-type",
            "c7i.2xlarge",
            "--",
            "t",
        ])
        .unwrap();
        assert_eq!(nested_type.check(), Ok(()));
        let metal_type = parse(&[
            "run",
            "--os",
            "windows",
            "--exclusive",
            "--instance-type",
            "c7i.metal-24xl",
            "--",
            "t",
        ])
        .unwrap();
        assert!(metal_type.check().is_err(), "bare metal needs --wsl --bare-metal");
    }

    #[test]
    fn the_staged_driver_is_used_only_with_the_pinned_sha256_and_size() {
        // RFC 4648's test vectors, and 32 bytes as S3 reports a SHA-256.
        assert_eq!(hex_to_base64("").as_deref(), Some(""));
        assert_eq!(hex_to_base64("66").as_deref(), Some("Zg=="));
        assert_eq!(hex_to_base64("666f").as_deref(), Some("Zm8="));
        assert_eq!(hex_to_base64("666f6f").as_deref(), Some("Zm9v"));
        assert_eq!(hex_to_base64("666f6f626172").as_deref(), Some("Zm9vYmFy"));
        assert_eq!(hex_to_base64("6"), None);
        assert_eq!(hex_to_base64("zz"), None);
        let empty_sha = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert_eq!(
            hex_to_base64(empty_sha).as_deref(),
            Some("47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=")
        );
        let pin = pins::S3Object { sha256: empty_sha, size: 7, ..pins::NVIDIA_GRID };
        let head = |size: u64, sha: Option<&str>| match sha {
            Some(sha) => serde_json::json!({"ContentLength": size, "ChecksumSHA256": sha}),
            None => serde_json::json!({"ContentLength": size}),
        };
        let good = "47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
        assert!(staged_as_pinned(&head(7, Some(good)), &pin));
        // A copy of the right size but another content (an older signed installer padded to
        // the size), or one S3 has no SHA-256 for, is not used.
        assert!(!staged_as_pinned(&head(7, Some("AAAA")), &pin));
        assert!(!staged_as_pinned(&head(7, None), &pin));
        assert!(!staged_as_pinned(&head(8, Some(good)), &pin));
    }

    #[test]
    fn gpu_runs_are_windows_desktop_runs_on_a_builder_of_their_own() {
        let parse = |argv: &[&str]| Cli::try_parse_from(argv).map(|cli| cli.args);
        let gpu = parse(&["run", "--os", "windows", "--desktop", "--gpu", "--", "test"]).unwrap();
        assert_eq!(gpu.check(), Ok(()));
        assert_eq!(gpu.hardware(), Hardware::Gpu);
        assert_eq!(gpu.image_kind(), ImageKind::Plain);
        assert!(exclusive(&gpu), "never kept warm");
        assert_eq!(gpu.lifetime_minutes(), 110);
        // The margin covers what the client allows the setup (20 minutes to SSM, 15 to the
        // desktop), SSM's grace after the timeout, and some minutes for the results.
        const { assert!(COSTLY_MARGIN_MINUTES >= 20 + 15 + (scripts::SSM_GRACE_SECS / 60) as u32 + 5) };
        assert!(parse(&["run", "--os", "windows", "--gpu", "--", "x"]).is_err(), "needs --desktop");
        assert!(
            parse(&["run", "--os", "windows", "--desktop", "--gpu", "--wsl", "--", "x"]).is_err()
        );
        let linux = parse(&["run", "--os", "linux-x64", "--desktop", "--gpu", "--", "x"]).unwrap();
        assert!(linux.check().is_err());
        // The longest lifetime still bounds a long run.
        let long =
            parse(&["run", "--os", "windows", "--desktop", "--gpu", "--timeout", "150", "--", "x"])
                .unwrap();
        assert_eq!(long.lifetime_minutes(), scripts::MAX_LIFETIME_MINUTES);
        assert_eq!(
            gpu_driver_key(&pins::NVIDIA_GRID),
            format!(
                "bundles/nvidia/{}/{}",
                pins::NVIDIA_GRID.version_id,
                pins::NVIDIA_GRID.file_name()
            )
        );
        assert!(
            gpu_driver_key(&pins::NVIDIA_GRID).starts_with("bundles/"),
            "builders read, not write"
        );
    }

    #[test]
    fn the_exit_code_file_wins_over_the_remapped_ssm_code() {
        assert_eq!(true_code(Some("194\n"), 1), 194);
        assert_eq!(true_code(Some("3010\r\n"), 1), 3010);
        assert_eq!(true_code(Some("0"), 0), 0);
        assert_eq!(true_code(None, 101), 101);
        assert_eq!(true_code(Some("garbage"), 2), 2);
        assert_eq!(true_code(None, -1), 1, "a script that did not end is a failure");
    }

    #[test]
    fn ssm_waits_longer_than_the_command_and_the_lease_longer_than_ssm() {
        for minutes in [5_u64, 60, 150] {
            let command = minutes * 60;
            assert_eq!(ssm_timeout_secs(command), command + 300);
            assert!(command + lease::TTL_MARGIN_SECS > ssm_timeout_secs(command));
        }
    }

    #[test]
    fn linux_and_as_system_runs_get_an_exclusive_builder() {
        let parse = |argv: &[&str]| Cli::try_parse_from(argv).unwrap().args;
        assert!(exclusive(&parse(&["run", "--os", "linux-arm64", "--", "check"])));
        assert!(exclusive(&parse(&["run", "--os", "windows", "--as-system", "--", "check"])));
        assert!(!exclusive(&parse(&["run", "--os", "windows", "--", "check"])));
    }
}
