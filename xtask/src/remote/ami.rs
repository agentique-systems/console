//! Builder images: `remote ami build|list|prune --os <os>`.
//!
//! `build` boots the OS's public base image (Ubuntu 24.04 LTS, or the latest Windows Server base
//! with SSM), runs the bake script ([`scripts::bake`]: pinned tools, the toolchain of
//! `rust-toolchain.toml`, the standard build user, and, from the checkout's `HEAD` sent as a
//! bundle like a run's, the dependency cache and the pinned libraries that `cargo xtask conpty`
//! and `cargo xtask vt` build), and snapshots the instance with `create-image --no-reboot`, so
//! the self-destruct timers of the bake instance stay armed. The image and its snapshot are
//! tagged `Purpose=ami` and `ConsoleCommit`. At most one current image per OS is kept: `build`
//! ends with `prune`, which deregisters older images and deletes their snapshots, except an
//! image a live builder still runs from (a later `prune` or `sweep` removes it once that builder
//! is gone). The checkout must be clean: an image is made from committed code only.
//!
//! An OS can have one more kind of image: `remote ami build --os windows --wsl` bakes the
//! `windows-wsl` image ([`ImageKind::Wsl`], tag `ConsoleImage=wsl`) for `remote run --wsl`, on a
//! builder with nested virtualization, in two parts with a restart between them (see `scripts`,
//! "WSL builders"). Each kind has its own current image.

use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde_json::{Value, json};

use super::aws::{ArgFile, array_at, str_at, tag};
use super::builder::{self, Launch, Outcome};
use super::lease::{self, S3Store};
use super::prices::Hardware;
use super::run as remote_run;
use super::scripts::{self, Source, Toolchain};
use super::setup::Infra;
use super::tags::{self, Tags};
use super::{Ctx, Os, clock};

/// The bake may run this long.
const BAKE_TIMEOUT_MINUTES: u64 = 150;

/// The second part of the `windows-wsl` bake may run this long.
const WSL_FINISH_TIMEOUT_MINUTES: u64 = 30;

/// How long the `windows-wsl` bake waits for the instance to come back from its restart.
const RESTART_WAIT: Duration = Duration::from_secs(15 * 60);

/// The tag that names an image's kind; an image without it is the plain image of its OS.
pub const KIND_KEY: &str = "ConsoleImage";

/// What an image holds beyond its OS's builder image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageKind {
    /// The builder image of its OS.
    Plain,
    /// `windows-wsl`: the Windows image plus WSL (its features, the pinned package, and the
    /// pinned Ubuntu root file system), for `remote run --wsl` on builders with nested
    /// virtualization (or bare metal).
    Wsl,
}

impl ImageKind {
    /// The `ConsoleImage` tag value (`None` for a plain image).
    pub fn tag(self) -> Option<&'static str> {
        match self {
            ImageKind::Plain => None,
            ImageKind::Wsl => Some("wsl"),
        }
    }

    /// Parses the `ConsoleImage` tag.
    pub fn from_tag(tag: Option<&str>) -> ImageKind {
        if tag == Some("wsl") { ImageKind::Wsl } else { ImageKind::Plain }
    }

    /// The name of the image of `os` of this kind, as `remote ami list` and the image names
    /// show it: `windows`, `windows-wsl`.
    pub fn label(self, os: Os) -> String {
        match self.tag() {
            Some(kind) => format!("{}-{kind}", os.name()),
            None => os.name().to_string(),
        }
    }
}

/// A machine image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    /// Image ID.
    pub id: String,
    /// Name.
    pub name: String,
    /// `ConsoleOs` tag (`None` for base images).
    pub os: Option<Os>,
    /// `ConsoleImage` tag.
    pub kind: ImageKind,
    /// Creation time.
    pub created_at: u64,
    /// State (`available`, `pending`, ...).
    pub state: String,
    /// Root device name, needed for the block device mapping at launch.
    pub root_device: String,
    /// Snapshot IDs of its volumes.
    pub snapshots: Vec<String>,
}

/// Parses `describe-images` output.
pub fn parse_images(value: &Value) -> Vec<Image> {
    array_at(value, "/Images")
        .iter()
        .filter_map(|i| {
            Some(Image {
                id: str_at(i, "/ImageId")?.to_string(),
                name: str_at(i, "/Name").unwrap_or("").to_string(),
                os: tag(i, tags::OS_KEY).and_then(Os::from_name),
                kind: ImageKind::from_tag(tag(i, KIND_KEY)),
                created_at: str_at(i, "/CreationDate").and_then(clock::parse_utc).unwrap_or(0),
                state: str_at(i, "/State").unwrap_or("").to_string(),
                root_device: str_at(i, "/RootDeviceName").unwrap_or("/dev/sda1").to_string(),
                snapshots: array_at(i, "/BlockDeviceMappings")
                    .iter()
                    .filter_map(|m| str_at(m, "/Ebs/SnapshotId").map(str::to_string))
                    .collect(),
            })
        })
        .collect()
}

/// The project's own images (owned by this account and tagged `Project=console`), newest first.
pub fn list_images(ctx: &Ctx) -> anyhow::Result<Vec<Image>> {
    let value = ctx.aws.json([
        "ec2",
        "describe-images",
        "--owners",
        "self",
        "--filters",
        &format!("Name=tag:Project,Values={}", tags::PROJECT),
    ])?;
    let mut images = parse_images(&value);
    images.sort_by_key(|i| std::cmp::Reverse(i.created_at));
    Ok(images)
}

/// Splits images into the current one per OS and kind (the newest available) and the rest.
pub fn split_current(images: &[Image]) -> (Vec<Image>, Vec<Image>) {
    let mut current: Vec<Image> = Vec::new();
    let mut older = Vec::new();
    let mut sorted = images.to_vec();
    sorted.sort_by_key(|i| std::cmp::Reverse(i.created_at));
    for image in sorted {
        let first_of_kind = image.state == "available"
            && image.os.is_some()
            && !current.iter().any(|c| c.os == image.os && c.kind == image.kind);
        if first_of_kind {
            current.push(image);
        } else if image.state != "pending" {
            older.push(image);
        }
    }
    (current, older)
}

/// The current plain image of `os`.
pub fn current(ctx: &Ctx, os: Os) -> anyhow::Result<Option<Image>> {
    current_of(ctx, os, ImageKind::Plain)
}

/// The current image of `os` of `kind`.
pub fn current_of(ctx: &Ctx, os: Os, kind: ImageKind) -> anyhow::Result<Option<Image>> {
    let (current, _) = split_current(&list_images(ctx)?);
    Ok(current.into_iter().find(|i| i.os == Some(os) && i.kind == kind))
}

/// Arguments for `cargo xtask remote ami`.
#[derive(clap::Args, Debug)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(clap::Subcommand, Debug)]
enum Action {
    /// Bake a new image for the OS (and prune older ones).
    Build {
        /// OS of the image.
        #[arg(long, value_enum)]
        os: Os,
        /// The `windows-wsl` image (with `--os windows`): WSL and Ubuntu 24.04 for
        /// `remote run --wsl`, baked on a builder with nested virtualization.
        #[arg(long)]
        wsl: bool,
    },
    /// List the project's images.
    List {
        /// Only this OS.
        #[arg(long, value_enum)]
        os: Option<Os>,
    },
    /// Deregister images older than the current one and delete their snapshots.
    Prune {
        /// OS of the images.
        #[arg(long, value_enum)]
        os: Os,
    },
}

/// Runs `cargo xtask remote ami ...`.
pub fn run(ctx: &Ctx, args: Args) -> anyhow::Result<()> {
    match args.action {
        Action::Build { os, wsl } => {
            let kind = if wsl { ImageKind::Wsl } else { ImageKind::Plain };
            if wsl && !os.is_windows() {
                bail!("--wsl needs --os windows");
            }
            build(ctx, os, kind)
        }
        Action::List { os } => {
            let (current, _) = split_current(&list_images(ctx)?);
            for image in list_images(ctx)? {
                if os.is_some() && image.os != os {
                    continue;
                }
                let mark = if current.contains(&image) { "current" } else { "old" };
                println!(
                    "{}  {:<12} {:<9} {:<7} {}  {}",
                    image.id,
                    image.os.map_or_else(|| "?".to_string(), |os| image.kind.label(os)),
                    image.state,
                    mark,
                    clock::format_utc(image.created_at),
                    image.name
                );
            }
            Ok(())
        }
        Action::Prune { os } => prune(ctx, Some(os), false).map(|_| ()),
    }
}

/// The images of `older` (of `os`, every OS for `None`) that prune may remove, and those it
/// keeps because a live builder (pending, running, stopping, or stopped) runs from them, with
/// that builder's ID.
pub fn prunable<'a>(
    older: &'a [Image],
    os: Option<Os>,
    live: &'a [builder::Builder],
) -> (Vec<&'a Image>, Vec<(&'a Image, &'a str)>) {
    let mut remove = Vec::new();
    let mut keep = Vec::new();
    for image in older.iter().filter(|i| os.is_none() || i.os == os) {
        match live.iter().find(|b| b.image == image.id) {
            Some(user) => keep.push((image, user.id.as_str())),
            None => remove.push(image),
        }
    }
    (remove, keep)
}

/// Deregisters every project image of `os` (every OS for `None`) except the current one and
/// those a live builder runs from, and deletes its snapshots. Returns the number of images
/// removed (or that would be, `dry_run`).
pub fn prune(ctx: &Ctx, os: Option<Os>, dry_run: bool) -> anyhow::Result<usize> {
    let (_, older) = split_current(&list_images(ctx)?);
    let live = builder::list(ctx, builder::CAP_STATES)?;
    let (remove, keep) = prunable(&older, os, &live);
    for (image, user) in keep {
        println!(
            "keep {} ({}): builder {user} runs from it; a later prune or sweep removes it",
            image.id, image.name
        );
    }
    let mut removed = 0;
    for image in remove {
        let verb = if dry_run { "would deregister" } else { "deregister" };
        println!("{verb} {} ({}) and delete {:?}", image.id, image.name, image.snapshots);
        removed += 1;
        if dry_run {
            continue;
        }
        ctx.aws.json(["ec2", "deregister-image", "--image-id", &image.id])?;
        for snapshot in &image.snapshots {
            delete_snapshot(ctx, snapshot)?;
        }
    }
    Ok(removed)
}

/// Deletes a snapshot after checking that it carries `Project=console`.
pub fn delete_snapshot(ctx: &Ctx, snapshot: &str) -> anyhow::Result<()> {
    let value = ctx.aws.json(["ec2", "describe-snapshots", "--snapshot-ids", snapshot])?;
    let found = array_at(&value, "/Snapshots").first().cloned().unwrap_or(Value::Null);
    if !tags::is_project(&found) {
        bail!("snapshot {snapshot} does not carry Project={}; not deleting it", tags::PROJECT);
    }
    ctx.aws.json(["ec2", "delete-snapshot", "--snapshot-id", snapshot])?;
    Ok(())
}

fn build(ctx: &Ctx, os: Os, kind: ImageKind) -> anyhow::Result<()> {
    let started = Instant::now();
    if remote_run::is_dirty(ctx)? {
        bail!("the checkout has uncommitted changes; an image is made from committed code only");
    }
    let toolchain_text = std::fs::read_to_string(ctx.root.join("rust-toolchain.toml"))
        .context("rust-toolchain.toml")?;
    let toolchain = Toolchain::parse(&toolchain_text)?;
    let infra = Infra::lookup(ctx)?;
    let commit = remote_run::head(ctx)?;
    // Time plus a random part: two bakes started in the same second get different bundles,
    // results, and image names.
    let id = clock::new_id();
    let run_id = format!("bake-{id}");
    let dir = ctx.root.join("target").join("remote").join(&run_id);
    std::fs::create_dir_all(&dir)?;
    let (bundle, size) = remote_run::upload_bundle(ctx, &run_id, &dir)?;
    println!("bake: bundle of {commit} uploaded ({} KiB)", size / 1024);
    let parameter = ctx.aws.json(["ssm", "get-parameter", "--name", os.base_image_parameter()])?;
    let base_id = str_at(&parameter, "/Parameter/Value").context("base image parameter")?;
    let base = parse_images(&ctx.aws.json(["ec2", "describe-images", "--image-ids", base_id])?)
        .into_iter()
        .next()
        .context("base image not found")?;
    println!(
        "bake: {} from {} ({}), Rust {}",
        kind.label(os),
        base.id,
        base.name,
        toolchain.channel
    );

    let launch = Launch {
        os,
        gpui: false,
        image: &base,
        purpose: "ami",
        lifetime_minutes: scripts::MAX_LIFETIME_MINUTES,
        reusable: false,
        desktop: false,
        // A bake runs for up to an hour; a spot interruption would lose all of it.
        spot: false,
        instance_type: None,
        scratch_gib: None,
        // The windows-wsl image is made where its builders run: its restart turns the
        // hypervisor on, which the bake checks.
        hardware: if kind == ImageKind::Wsl { Hardware::Nested } else { Hardware::Standard },
        gpu_driver: None,
    };
    let bake_instance = builder::launch(ctx, &infra, &launch)?;
    let store = S3Store::new(&ctx.aws, ctx.bucket());
    let ttl = BAKE_TIMEOUT_MINUTES * 60 + 3600;
    let bucket = ctx.bucket();
    let source = Source { bucket: &bucket, region: &ctx.region, bundle: &bundle, commit: &commit };
    // The lease tells `sweep` that the bake instance is busy; without it, do not bake at all.
    let held = lease::acquire(&store, &bake_instance.id, &run_id, clock::now(), ttl);
    let result = match &held {
        Ok(Some(_)) => bake_on(ctx, os, kind, &toolchain, &source, &bake_instance, &id, started),
        Ok(None) => Err(anyhow::anyhow!("the new bake instance has no free lease")),
        Err(error) => Err(anyhow::anyhow!("cannot take the bake lease: {error:#}")),
    };
    if let Ok(Some(held)) = &held
        && let Err(error) = lease::release(&store, held)
    {
        eprintln!("warning: releasing the bake lease failed: {error:#}");
    }
    match builder::terminate(ctx, std::slice::from_ref(&bake_instance.id)) {
        Ok(()) => println!("bake: terminated {}", bake_instance.id),
        Err(error) => eprintln!(
            "warning: terminating {} failed: {error:#}; it powers itself off within {} minutes \
             at most, or run `cargo xtask remote sweep --all`",
            bake_instance.id,
            scripts::MAX_LIFETIME_MINUTES
        ),
    }
    let image = result?;
    prune(ctx, Some(os), false)?;
    println!("bake: {} ready in {} min", image, started.elapsed().as_secs() / 60);
    Ok(())
}

/// The name of the image a bake makes: `console-<os>[-wsl]-<bake ID>`. Image names are unique
/// per account and region, so the name carries the bake ID's random part as well as its time.
fn image_name(os: Os, kind: ImageKind, bake_id: &str) -> String {
    format!("console-{}-{bake_id}", kind.label(os))
}

/// The tags of a baked image and its snapshot.
fn image_tags(os: Os, kind: ImageKind, toolchain: &str, commit: &str) -> Tags {
    let tags = Tags::new("ami", None)
        .with(tags::OS_KEY, os.name())
        .with("ConsoleToolchain", toolchain)
        .with("ConsoleCommit", commit);
    match kind.tag() {
        Some(value) => tags.with(KIND_KEY, value),
        None => tags,
    }
}

/// Sends one part of a bake and follows it to a successful end.
fn bake_part(
    ctx: &Ctx,
    instance: &builder::Builder,
    os: Os,
    script: &str,
    timeout_minutes: u64,
    comment: &str,
) -> anyhow::Result<()> {
    let command = builder::send(ctx, instance, os, script, timeout_minutes * 60, comment)?;
    let mut log = Vec::new();
    match builder::follow(ctx, instance, &command, &mut log)? {
        Outcome::Finished { status, code } if status == "Success" && code == 0 => Ok(()),
        Outcome::Finished { status, code } => bail!("bake failed: {status}, exit code {code}"),
        Outcome::Lost(reason) => bail!("bake instance lost: {reason}"),
        Outcome::Abandoned(reason) => bail!("bake abandoned: {reason}"),
    }
}

/// Waits until the bake instance has booted again after the restart the first part of the
/// `windows-wsl` bake requested (a short probe through SSM, sent again until it says so).
fn wait_restarted(ctx: &Ctx, instance: &builder::Builder) -> anyhow::Result<()> {
    let started = Instant::now();
    // The restart begins 30 seconds after the first part ended.
    std::thread::sleep(Duration::from_secs(60));
    let probe = scripts::bake_wsl_restarted();
    loop {
        let result = builder::wait_online(ctx, &instance.id, RESTART_WAIT).and_then(|_| {
            builder::run_short(ctx, instance, Os::Windows, &probe, "console bake restart probe")
        });
        match result {
            Ok(output) => {
                println!("bake: {}", output.trim());
                return Ok(());
            }
            Err(error) if started.elapsed() < RESTART_WAIT => {
                println!("bake: not back yet ({error:#}); probing again");
                std::thread::sleep(Duration::from_secs(20));
            }
            Err(error) => bail!(
                "{}: not back from its restart after {} minutes: {error:#}",
                instance.id,
                RESTART_WAIT.as_secs() / 60
            ),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn bake_on(
    ctx: &Ctx,
    os: Os,
    kind: ImageKind,
    toolchain: &Toolchain,
    source: &Source<'_>,
    instance: &builder::Builder,
    id: &str,
    started: Instant,
) -> anyhow::Result<String> {
    builder::wait_online(ctx, &instance.id, Duration::from_secs(20 * 60))?;
    println!("bake: {} online after {} s", instance.id, started.elapsed().as_secs());
    let wsl = kind == ImageKind::Wsl;
    let script = scripts::bake(os, toolchain, source, wsl);
    let comment = format!("console remote ami build {}", kind.label(os));
    bake_part(ctx, instance, os, &script, BAKE_TIMEOUT_MINUTES, &comment)?;
    println!("bake: tools installed after {} min", started.elapsed().as_secs() / 60);
    if wsl {
        wait_restarted(ctx, instance)?;
        let finish = scripts::bake_wsl_finish();
        bake_part(ctx, instance, os, &finish, WSL_FINISH_TIMEOUT_MINUTES, &comment)?;
        println!("bake: WSL ready after {} min", started.elapsed().as_secs() / 60);
    }

    let name = image_name(os, kind, id);
    let tags = image_tags(os, kind, &toolchain.channel, source.commit);
    let request = json!({
        "InstanceId": instance.id,
        "Name": name,
        "Description": format!(
            "Console {} builder, Rust {}, libraries of {}",
            kind.label(os),
            toolchain.channel,
            source.commit
        ),
        "NoReboot": true,
        "TagSpecifications": tags.specifications(&["image", "snapshot"]),
    });
    let request = ArgFile::new(&request.to_string())?;
    let created = ctx.aws.json(["ec2", "create-image", "--cli-input-json", &request.uri()])?;
    let image = str_at(&created, "/ImageId").context("create-image: no ImageId")?.to_string();
    println!("bake: creating image {image} ({name})");
    let deadline = Instant::now() + Duration::from_secs(90 * 60);
    loop {
        std::thread::sleep(Duration::from_secs(20));
        let found =
            parse_images(&ctx.aws.json(["ec2", "describe-images", "--image-ids", &image])?);
        match found.first().map(|i| i.state.as_str()) {
            Some("available") => break,
            Some("pending") | None => {}
            Some(other) => bail!("image {image} is {other}"),
        }
        if Instant::now() > deadline {
            bail!("image {image} not available after 90 minutes");
        }
    }
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bake_names_its_image_after_its_id_with_the_random_part() {
        let id = clock::new_id();
        let name = image_name(Os::Windows, ImageKind::Plain, &id);
        assert_eq!(name, format!("console-windows-{id}"));
        assert!(name.ends_with(&id[id.len() - 4..]), "{name}");
        assert_eq!(
            image_name(Os::Windows, ImageKind::Wsl, &id),
            format!("console-windows-wsl-{id}")
        );
    }

    #[test]
    fn the_wsl_image_is_tagged_as_its_own_kind_and_the_plain_one_is_not() {
        let plain = image_tags(Os::Windows, ImageKind::Plain, "1.97.1", "abc1234").list();
        assert!(!plain.to_string().contains(KIND_KEY));
        let wsl = image_tags(Os::Windows, ImageKind::Wsl, "1.97.1", "abc1234").list();
        assert!(wsl.to_string().contains(r#"{"Key":"ConsoleImage","Value":"wsl"}"#));
        assert!(wsl.to_string().contains(r#"{"Key":"ConsoleOs","Value":"windows"}"#));
        assert!(wsl.to_string().contains(r#"{"Key":"Project","Value":"console"}"#));
        for kind in [ImageKind::Plain, ImageKind::Wsl] {
            assert_eq!(ImageKind::from_tag(kind.tag()), kind);
        }
        assert_eq!(ImageKind::Wsl.label(Os::Windows), "windows-wsl");
        assert_eq!(ImageKind::Plain.label(Os::LinuxX64), "linux-x64");
    }

    #[test]
    fn each_kind_of_image_has_its_own_current_one_and_prune_keeps_both() {
        let wsl = |id: &str, created| Image {
            kind: ImageKind::Wsl,
            ..image(id, Some(Os::Windows), created, "available")
        };
        let images = vec![
            image("w-plain-old", Some(Os::Windows), 1, "available"),
            wsl("w-wsl-old", 2),
            image("w-plain", Some(Os::Windows), 3, "available"),
            wsl("w-wsl", 4),
        ];
        let (current, older) = split_current(&images);
        let ids = |list: &[Image]| list.iter().map(|i| i.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&current), ["w-wsl", "w-plain"]);
        assert_eq!(ids(&older), ["w-wsl-old", "w-plain-old"]);
        let (remove, keep) = prunable(&older, Some(Os::Windows), &[]);
        assert_eq!(remove.len(), 2);
        assert!(keep.is_empty());
    }

    #[test]
    fn prune_keeps_an_image_a_live_builder_runs_from() {
        let older = vec![
            image("ami-old-win", Some(Os::Windows), 1, "available"),
            image("ami-old-linux", Some(Os::LinuxArm64), 1, "available"),
        ];
        let value = json!({"Reservations": [{"Instances": [
            {"InstanceId": "i-theirs", "State": {"Name": "running"}, "ImageId": "ami-old-win",
             "Tags": [{"Key": "Project", "Value": "console"}]}
        ]}]});
        let live = builder::parse_instances(&value);
        let (remove, keep) = prunable(&older, None, &live);
        assert_eq!(remove.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["ami-old-linux"]);
        assert_eq!(
            keep.iter().map(|(i, b)| (i.id.as_str(), *b)).collect::<Vec<_>>(),
            [("ami-old-win", "i-theirs")]
        );
        let (remove, keep) = prunable(&older, Some(Os::LinuxArm64), &live);
        assert_eq!((remove.len(), keep.len()), (1, 0));
        let (remove, keep) = prunable(&older, Some(Os::Windows), &[]);
        assert_eq!((remove.len(), keep.len()), (1, 0));
    }

    fn image(id: &str, os: Option<Os>, created: u64, state: &str) -> Image {
        Image {
            id: id.into(),
            name: id.into(),
            os,
            kind: ImageKind::Plain,
            created_at: created,
            state: state.into(),
            root_device: "/dev/sda1".into(),
            snapshots: vec![format!("snap-{id}")],
        }
    }

    #[test]
    fn the_newest_available_image_per_os_is_current_and_pending_ones_are_kept() {
        let images = vec![
            image("l-old", Some(Os::LinuxArm64), 1, "available"),
            image("l-new", Some(Os::LinuxArm64), 3, "available"),
            image("w-pending", Some(Os::Windows), 5, "pending"),
            image("w-cur", Some(Os::Windows), 2, "available"),
            image("w-failed", Some(Os::Windows), 4, "failed"),
            image("no-os", None, 9, "available"),
        ];
        let (current, older) = split_current(&images);
        let ids = |list: &[Image]| list.iter().map(|i| i.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&current), ["l-new", "w-cur"]);
        assert_eq!(ids(&older), ["no-os", "w-failed", "l-old"]);
    }

    #[test]
    fn describe_images_output_is_parsed() {
        let value = json!({"Images": [{
            "ImageId": "ami-1", "Name": "console-windows-x", "State": "available",
            "CreationDate": "2026-11-15T19:04:05.000Z", "RootDeviceName": "/dev/sda1",
            "BlockDeviceMappings": [{"DeviceName": "/dev/sda1", "Ebs": {"SnapshotId": "snap-1"}}],
            "Tags": [{"Key": "Project", "Value": "console"}, {"Key": "ConsoleOs", "Value": "windows"}]
        }]});
        let images = parse_images(&value);
        assert_eq!(images[0].os, Some(Os::Windows));
        assert_eq!(images[0].snapshots, ["snap-1"]);
        assert_eq!(images[0].created_at, 1_794_769_445);
    }
}
