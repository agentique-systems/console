//! Builders: launching (spot first), finding warm ones, waiting for SSM, sending a script, and
//! following its output; terminating only instances tagged `Project=console`.
//!
//! Launches are serialised through an S3 lease (`leases/launch-lock/0`), held from
//! counting the live builders (pending, running, stopping, stopped) until the new instance
//! shows in that count, so two launches cannot both pass the limit. A lock left by a process
//! that died frees itself after ten minutes; launches meanwhile wait up to three minutes, then
//! fail. Because a lock can expire while a slow launch still holds it, every launch counts
//! again once its instance shows in the count: if the count is then above the limit, another
//! launch got past the expired lock, and this launch terminates its own instance and fails (of
//! two overlapping launches, the one that counts last sees both instances). A launch first
//! checks the builder limit (`max_builders`, default 6) and the budget. It always sets:
//! shutdown behaviour `terminate`; IMDSv2 required, with instance tags readable from metadata;
//! a gp3 root volume deleted on termination and, only for `remote run --scratch-volume`, one
//! empty gp3 data volume (no snapshot), also deleted on termination; the `console-builder`
//! security group (no inbound rules) in a default subnet; the builder instance profile; no key
//! pair; user data that installs the guard (lifetime and idle check, [`scripts`]) and, on a
//! desktop builder, the auto-logon; and tags on the instance, its volume, its network
//! interface, and (for spot) its spot request.
//!
//! A desktop builder restarts once after its first boot to log its standard user on;
//! [`wait_desktop`] waits until that session exists before the first run is sent.
//!
//! A launch's [`Hardware`] decides its candidate types (see `prices`) and is recorded in the
//! `ConsoleHardware` tag. A nested builder (`remote run --wsl`) is launched with nested
//! virtualization enabled (`CpuOptions`). A bare-metal or GPU launch is refused when today's
//! (UTC) launches of its hardware, with this one, would take more than its daily builder
//! lifetime ([`prices::METAL_MINUTES_PER_DAY`], [`prices::GPU_MINUTES_PER_DAY`]): each launch
//! records its lifetime in the bucket (`leases/<hardware>-<date>/<instance>`, under the launch
//! lock, which serialises the count and the record). A GPU builder's user data installs the
//! NVIDIA driver (see `scripts`).
//!
//! [`follow`] survives transient AWS errors. When it cannot reach AWS for
//! [`FOLLOW_GIVE_UP`] in a row, it cancels the command and reports the run abandoned; the
//! run's lease is then left to expire, because the command may still be running.

use std::io::Write as _;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde_json::{Value, json};

use super::aws::{ArgFile, ErrorKind, array_at, str_at, tag};
use super::lease::{self, S3Store};
use super::prices::{self, Hardware, Offer};
use super::setup::Infra;
use super::tags::{self, Tags};
use super::{Ctx, LOG_GROUP, Os, ami, budget, clock, scripts};

/// Spot offers tried before falling back to on-demand. Offers are one type per zone, cheapest
/// first, so with three zones six attempts also reach the next-cheapest type.
const SPOT_ATTEMPTS: usize = 6;

/// A running (or recently running) project instance.
#[derive(Clone, Debug, PartialEq)]
pub struct Builder {
    /// Instance ID.
    pub id: String,
    /// Instance state name.
    pub state: String,
    /// Instance type.
    pub itype: String,
    /// Availability zone.
    pub zone: String,
    /// Spot (true) or on-demand.
    pub spot: bool,
    /// `ConsoleOs` tag.
    pub os: Option<Os>,
    /// `Purpose` tag.
    pub purpose: String,
    /// Launch time.
    pub launched_at: u64,
    /// `ExpiresAt` tag.
    pub expires_at: Option<u64>,
    /// `ConsoleMemGiB` tag.
    pub memory_gib: u64,
    /// The image it was launched from.
    pub image: String,
    /// `ConsoleReuse=yes` or `desktop`: other runs may share it.
    pub reusable: bool,
    /// `ConsoleReuse=desktop`: a desktop builder (takes only `--desktop` runs).
    pub desktop: bool,
    /// `ConsoleHardware` tag (standard when absent).
    pub hardware: Hardware,
}

/// Parses the instances of `describe-instances` output.
pub fn parse_instances(value: &Value) -> Vec<Builder> {
    array_at(value, "/Reservations")
        .iter()
        .flat_map(|r| array_at(r, "/Instances"))
        .filter(|i| tags::is_project(i))
        .filter_map(|i| {
            Some(Builder {
                id: str_at(i, "/InstanceId")?.to_string(),
                state: str_at(i, "/State/Name").unwrap_or("").to_string(),
                itype: str_at(i, "/InstanceType").unwrap_or("").to_string(),
                zone: str_at(i, "/Placement/AvailabilityZone").unwrap_or("").to_string(),
                spot: str_at(i, "/InstanceLifecycle") == Some("spot"),
                os: tag(i, tags::OS_KEY).and_then(Os::from_name),
                purpose: tag(i, "Purpose").unwrap_or("").to_string(),
                launched_at: str_at(i, "/LaunchTime").and_then(clock::parse_utc).unwrap_or(0),
                expires_at: tag(i, "ExpiresAt").and_then(clock::parse_utc),
                memory_gib: tag(i, tags::MEMORY_KEY).and_then(|m| m.parse().ok()).unwrap_or(0),
                image: str_at(i, "/ImageId").unwrap_or("").to_string(),
                reusable: matches!(tag(i, tags::REUSE_KEY), Some("serial" | "desktop")),
                desktop: tag(i, tags::REUSE_KEY) == Some("desktop"),
                hardware: Hardware::from_tag(tag(i, tags::HARDWARE_KEY)),
            })
        })
        .collect()
}

/// Project instances in any of `states` (for example `pending,running`).
pub fn list(ctx: &Ctx, states: &str) -> anyhow::Result<Vec<Builder>> {
    let value = ctx.aws.json([
        "ec2",
        "describe-instances",
        "--filters",
        &format!("Name=tag:Project,Values={}", tags::PROJECT),
        &format!("Name=instance-state-name,Values={states}"),
    ])?;
    Ok(parse_instances(&value))
}

/// Running builders of `os` that may take a run: marked shareable (`ConsoleReuse`), of the
/// run's kind (a desktop run takes only desktop builders, any other run never takes one) and
/// hardware, launched from the current `image` of the run's kind (so a new image takes effect at
/// once), not an image bake, enough memory, and at least `min_remaining` seconds before their
/// lifetime ends. Newest first.
#[allow(clippy::too_many_arguments)]
pub fn warm(
    builders: &[Builder],
    os: Os,
    desktop: bool,
    hardware: Hardware,
    image: &str,
    floor_gib: u64,
    now: u64,
    min_remaining: u64,
) -> Vec<Builder> {
    let mut warm: Vec<Builder> = builders
        .iter()
        .filter(|b| b.state == "running" && b.os == Some(os) && b.reusable && b.purpose != "ami")
        .filter(|b| b.desktop == desktop && b.hardware == hardware)
        .filter(|b| b.image == image && b.memory_gib >= floor_gib)
        .filter(|b| b.expires_at.is_some_and(|e| e >= now + min_remaining))
        .cloned()
        .collect();
    warm.sort_by_key(|b| std::cmp::Reverse(b.launched_at));
    warm
}

/// What to launch.
pub struct Launch<'a> {
    /// OS of the builder.
    pub os: Os,
    /// Apply the Windows GPUI memory floor.
    pub gpui: bool,
    /// Image to boot.
    pub image: &'a ami::Image,
    /// `Purpose` tag.
    pub purpose: &'a str,
    /// Lifetime in minutes (`ExpiresAt`, which the builder's guard enforces).
    pub lifetime_minutes: u32,
    /// Later runs may use it (`ConsoleReuse=serial`, or `desktop` for a desktop builder).
    pub reusable: bool,
    /// A Windows desktop builder (`ConsoleReuse=desktop`): its user data also sets up the
    /// auto-logon of the standard user and restarts it once.
    pub desktop: bool,
    /// Try spot offers first (runs, whose interruption costs one retry), or launch on demand
    /// only (bakes, whose interruption loses up to an hour of work).
    pub spot: bool,
    /// Launch only this instance type (the reference builder of `cargo xtask bench`; one of
    /// [`prices::candidates`]); `None`: the cheapest eligible type.
    pub instance_type: Option<&'a str>,
    /// Attach a fresh, empty gp3 data volume of this many GiB at launch (`remote run
    /// --scratch-volume`, whose job formats and mounts it): created without a snapshot, so its
    /// blocks are not restored lazily like the root volume's; deleted with the instance and
    /// tagged like it.
    pub scratch_gib: Option<u32>,
    /// What the builder needs beyond its OS: its candidate types, nested virtualization
    /// enabled at launch for [`Hardware::Nested`], the daily cap for [`Hardware::Metal`].
    pub hardware: Hardware,
    /// A GPU desktop builder's NVIDIA driver, which its user data installs.
    pub gpu_driver: Option<&'a scripts::GpuDriver<'a>>,
}

/// The device name of the scratch volume in the launch request ([`Launch::scratch_gib`]). On
/// the Nitro types the builders run on, every EBS volume is an NVMe disk whatever its name, so
/// the job finds the volume by its size and emptiness, not by this name.
pub fn scratch_device(os: Os) -> &'static str {
    if os.is_windows() { "xvdf" } else { "/dev/sdf" }
}

/// The offers of `instance_type` (every zone it is offered in, cheapest first as in `offers`),
/// or all of them when no type is asked for. Fails when the type is not eligible (for example
/// below the memory floor), because a reference builder never falls back to another type.
pub fn restrict_to_type(
    offers: Vec<Offer>,
    instance_type: Option<&str>,
) -> Result<Vec<Offer>, String> {
    let Some(wanted) = instance_type else { return Ok(offers) };
    let chosen: Vec<Offer> = offers.into_iter().filter(|offer| offer.itype == wanted).collect();
    if chosen.is_empty() {
        return Err(format!("{wanted} is not offered or not eligible for this run"));
    }
    Ok(chosen)
}

/// The offers a launch tries in order, each with spot (true) or on demand: with `spot`, the
/// first [`SPOT_ATTEMPTS`] offers on spot and then `best` on demand; without, `best` on demand
/// only. GPU and bare-metal types (launched only when a run asks for them, and often without
/// capacity in a zone) are tried in every offer: each on spot (with `spot`), then each on
/// demand.
fn market_attempts<'o>(
    offers: &'o [Offer],
    best: &'o Offer,
    spot: bool,
    hardware: Hardware,
) -> Vec<(&'o Offer, bool)> {
    if hardware.costly() {
        let on_spot = offers.iter().filter(|_| spot).map(|o| (o, true));
        return on_spot.chain(offers.iter().map(|o| (o, false))).collect();
    }
    let spot_offers = if spot { SPOT_ATTEMPTS } else { 0 };
    let mut attempts: Vec<(&Offer, bool)> =
        offers.iter().take(spot_offers).map(|o| (o, true)).collect();
    attempts.push((best, false));
    attempts
}

/// `Ok` when one more builder may start next to `running` live ones.
pub fn check_capacity(running: usize, max_builders: u32) -> Result<(), String> {
    if running >= max_builders as usize {
        return Err(format!(
            "{running} Console builders are already running (the limit is {max_builders}, \
             `max_builders` in .console-dev/remote.toml); wait for one to finish or run \
             `cargo xtask remote sweep`"
        ));
    }
    Ok(())
}

/// The `ConsoleReuse` value of a launch: `desktop` for a desktop builder, `serial` for one
/// later runs may use, `no` for one that serves one run (see [`tags::REUSE_KEY`]).
pub fn reuse_tag(launch: &Launch<'_>) -> &'static str {
    match (launch.desktop, launch.reusable) {
        (true, true) => "desktop",
        (false, true) => "serial",
        // A desktop builder no later run may take (a fresh machine, see `fresh`).
        (_, false) => "no",
    }
}

/// The `RunInstances` request for one offer.
pub fn run_instances_request(
    launch: &Launch<'_>,
    offer: &Offer,
    subnet: &str,
    security_group: &str,
    instance_profile: &str,
    spot: bool,
    now: u64,
) -> Value {
    let expires = now + u64::from(launch.lifetime_minutes) * 60;
    let tags = Tags::new(launch.purpose, Some(expires))
        .with(tags::OS_KEY, launch.os.name())
        .with(tags::MEMORY_KEY, &offer.memory_gib.to_string())
        .with(tags::REUSE_KEY, reuse_tag(launch))
        .with(tags::HARDWARE_KEY, launch.hardware.name());
    let mut resources = vec!["instance", "volume", "network-interface"];
    if spot {
        resources.push("spot-instances-request");
    }
    // The tags of resource type `volume` go on every volume created at launch, the scratch
    // volume included.
    let mut disks = vec![json!({
        "DeviceName": launch.image.root_device,
        "Ebs": {"VolumeSize": launch.os.volume_gib(), "VolumeType": "gp3",
                "DeleteOnTermination": true},
    })];
    if let Some(gib) = launch.scratch_gib {
        // No `SnapshotId`: a new, empty volume, at gp3's baseline performance from its first
        // block (3,000 IOPS, 125 MiB/s).
        disks.push(json!({
            "DeviceName": scratch_device(launch.os),
            "Ebs": {"VolumeSize": gib, "VolumeType": "gp3", "DeleteOnTermination": true},
        }));
    }
    let mut request = json!({
        "ImageId": launch.image.id,
        "InstanceType": offer.itype,
        "MinCount": 1,
        "MaxCount": 1,
        "SubnetId": subnet,
        "SecurityGroupIds": [security_group],
        "IamInstanceProfile": {"Name": instance_profile},
        "InstanceInitiatedShutdownBehavior": "terminate",
        // Tags in instance metadata: the guard reads its deadline from `ExpiresAt`.
        "MetadataOptions": {"HttpTokens": "required", "HttpEndpoint": "enabled",
                            "HttpPutResponseHopLimit": 1, "InstanceMetadataTags": "enabled"},
        "BlockDeviceMappings": disks,
        "TagSpecifications": tags.specifications(&resources),
    });
    if spot {
        request["InstanceMarketOptions"] = json!({
            "MarketType": "spot",
            "SpotOptions": {"SpotInstanceType": "one-time",
                            "InstanceInterruptionBehavior": "terminate"},
        });
    }
    if launch.hardware == Hardware::Nested {
        // Hyper-V as the guest's hypervisor (WSL2); EC2 refuses it on types without it.
        request["CpuOptions"] = json!({"NestedVirtualization": "enabled"});
    }
    request
}

/// The UTC day a launch at `now` is charged to (`YYYY-MM-DD`).
pub fn ledger_day(now: u64) -> String {
    clock::format_utc(now).chars().take(10).collect()
}

/// The prefix of the records of the launches of `hardware` on `day`
/// (`leases/<hardware>-<day>/`; the bucket's `leases/` prefix expires after three days).
fn ledger_prefix(hardware: Hardware, day: &str) -> String {
    format!("leases/{}-{day}/", hardware.name())
}

/// `Ok` when a launch of `hardware` with a lifetime of `minutes` fits beside today's launches of
/// it, which took `charged` minutes of lifetime together, within `cap` minutes a day.
pub fn check_daily_budget(
    hardware: Hardware,
    cap: u32,
    charged: u32,
    minutes: u32,
) -> Result<(), String> {
    if charged.saturating_add(minutes) > cap {
        return Err(format!(
            "{} builders have used {charged} of {cap} minutes of lifetime today (UTC); this \
             launch needs {minutes} (a shorter --timeout needs less)",
            hardware.name()
        ));
    }
    Ok(())
}

/// The minutes of lifetime today's launches of `hardware` took (each record holds its minutes;
/// one that cannot be read counts as `cap`, a whole day's worth).
fn daily_charged(
    store: &dyn lease::Store,
    hardware: Hardware,
    cap: u32,
    day: &str,
) -> anyhow::Result<u32> {
    let mut charged = 0_u32;
    for key in store.list(&ledger_prefix(hardware, day))? {
        if let Some((_, text)) = store.get(&key)? {
            let minutes = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("minutes").and_then(Value::as_u64))
                .and_then(|m| u32::try_from(m).ok())
                .unwrap_or(cap);
            charged = charged.saturating_add(minutes);
        }
    }
    Ok(charged)
}

/// Instance states that count against the builder limit: everything that exists and may run.
pub const CAP_STATES: &str = "pending,running,stopping,stopped";

/// Launches are serialised through this lease (`leases/launch-lock/0`, the same
/// S3 conditional writes as run leases), so two launches cannot both pass the builder limit.
const LAUNCH_LOCK: &str = "launch-lock";

/// A launch lock left by a process that died frees itself after this long.
const LAUNCH_LOCK_TTL_SECS: u64 = 10 * 60;

/// How long a launch waits for another launch to finish.
const LAUNCH_LOCK_WAIT: Duration = Duration::from_secs(3 * 60);

/// Takes the launch lock, waiting up to `wait` for another launch to finish.
fn take_launch_lock(
    store: &dyn lease::Store,
    holder: &str,
    wait: Duration,
) -> anyhow::Result<lease::Lease> {
    let started = Instant::now();
    loop {
        let now = clock::now();
        if let Some(lock) = lease::acquire(store, LAUNCH_LOCK, holder, now, LAUNCH_LOCK_TTL_SECS)? {
            return Ok(lock);
        }
        if started.elapsed() >= wait {
            bail!(
                "another launch holds leases/{LAUNCH_LOCK}/0; try again (a lock left by a \
                 process that died frees itself within {} minutes)",
                LAUNCH_LOCK_TTL_SECS / 60
            );
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Launches one builder under the launch lock: builder limit, budget guard, instance choice,
/// the attempts of [`market_attempts`]. The lock is given
/// back once the new instance shows in the count the next launch makes; that count is checked
/// against the limit once more (see the module documentation).
pub fn launch(ctx: &Ctx, infra: &Infra, launch: &Launch<'_>) -> anyhow::Result<Builder> {
    let store = S3Store::new(&ctx.aws, ctx.bucket());
    let holder = format!("launch-{}-{}", std::process::id(), clock::now());
    let lock = take_launch_lock(&store, &holder, LAUNCH_LOCK_WAIT)?;
    let cap = launch.hardware.daily_minutes();
    let day = ledger_day(clock::now());
    let allowed = match cap {
        Some(cap) => daily_charged(&store, launch.hardware, cap, &day).and_then(|charged| {
            check_daily_budget(launch.hardware, cap, charged, launch.lifetime_minutes)
                .map_err(anyhow::Error::msg)
        }),
        None => Ok(()),
    };
    let result = allowed.and_then(|()| launch_counted(ctx, infra, launch)).and_then(|builder| {
        if cap.is_some() {
            // Recorded under the launch lock, so the next launch of this hardware counts it.
            let key = format!("{}{}", ledger_prefix(launch.hardware, &day), builder.id);
            let record = json!({"minutes": launch.lifetime_minutes, "run": launch.purpose});
            if let Err(error) = lease::Store::create(&store, &key, &record.to_string()) {
                if let Err(error) = terminate(ctx, std::slice::from_ref(&builder.id)) {
                    eprintln!("warning: terminating {} failed: {error:#}", builder.id);
                }
                bail!(
                    "recording the {} launch failed ({error:#}); terminated {}",
                    launch.hardware.name(),
                    builder.id
                );
            }
        }
        let live = count_with(ctx, &builder.id);
        match check_count_after_launch(live, ctx.max_builders) {
            Ok(()) => Ok(builder),
            Err(reason) => {
                if let Err(error) = terminate(ctx, std::slice::from_ref(&builder.id)) {
                    eprintln!("warning: terminating {} failed: {error:#}", builder.id);
                }
                bail!("{reason}; terminated {}", builder.id)
            }
        }
    });
    if let Err(error) = lease::release(&store, &lock) {
        eprintln!("warning: releasing the launch lock failed (it expires by itself): {error:#}");
    }
    result
}

/// The number of live builders once `id` shows among them (waiting up to a minute for it); if
/// it never shows, the last count plus one, so that it is never undercounted.
fn count_with(ctx: &Ctx, id: &str) -> usize {
    let started = Instant::now();
    let mut last = 0;
    loop {
        if let Ok(live) = list(ctx, CAP_STATES) {
            if live.iter().any(|b| b.id == id) {
                return live.len();
            }
            last = live.len();
        }
        if started.elapsed() > Duration::from_secs(60) {
            eprintln!("warning: {id} does not show in the builder count yet");
            return last + 1;
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// `Ok` when `live` builders, the new one included, are within the limit. Above it, another
/// launch got past an expired launch lock, and the new builder must go.
pub fn check_count_after_launch(live: usize, max_builders: u32) -> Result<(), String> {
    if live > max_builders as usize {
        return Err(format!(
            "{live} Console builders exist after this launch, more than the limit of \
             {max_builders} (another launch ran at the same time)"
        ));
    }
    Ok(())
}

fn launch_counted(ctx: &Ctx, infra: &Infra, launch: &Launch<'_>) -> anyhow::Result<Builder> {
    let running = list(ctx, CAP_STATES)?.len();
    check_capacity(running, ctx.max_builders).map_err(anyhow::Error::msg)?;
    budget::guard(ctx)?;
    let rows = prices::table(ctx, launch.os, launch.gpui, launch.hardware, &infra.zones())?;
    let offers = restrict_to_type(prices::eligible(&rows), launch.instance_type)
        .map_err(anyhow::Error::msg)?;
    let Some(best) = offers.first() else {
        bail!(
            "no eligible instance type for {} ({} hardware)",
            launch.os.name(),
            launch.hardware.name()
        );
    };
    let data = scripts::user_data(launch.os, launch.desktop, launch.gpu_driver);
    let user_data = ArgFile::new(&data)?;
    let mut last_error = None;
    for (offer, spot) in market_attempts(&offers, best, launch.spot, launch.hardware) {
        let subnet = infra.subnet(&offer.zone).context("no subnet for the offer's zone")?;
        let request = run_instances_request(
            launch,
            offer,
            subnet,
            &infra.security_group,
            &ctx.role_name(),
            spot,
            clock::now(),
        );
        let request = ArgFile::new(&request.to_string())?;
        let price = if spot {
            format!("spot, ${:.4}/h", offer.price)
        } else {
            match prices::on_demand_price(ctx, launch.os, &offer.itype) {
                Some(price) => format!("on-demand, ${price:.4}/h"),
                None => "on-demand, price not read".to_string(),
            }
        };
        println!("launch: {} {} in {} ({price})", launch.os.name(), offer.itype, offer.zone);
        // The instance profile can take a few seconds to become usable after `setup`.
        let mut result = Err(None);
        for _ in 0..6 {
            match ctx.aws.json([
                "ec2",
                "run-instances",
                "--cli-input-json",
                &request.uri(),
                "--user-data",
                &user_data.uri(),
            ]) {
                Ok(value) => {
                    result = Ok(value);
                    break;
                }
                Err(error) if error.detail.contains("Invalid IAM Instance Profile") => {
                    result = Err(Some(error));
                    std::thread::sleep(Duration::from_secs(10));
                }
                Err(error) => {
                    result = Err(Some(error));
                    break;
                }
            }
        }
        match result {
            Ok(value) => {
                let id = str_at(&value, "/Instances/0/InstanceId").context("no InstanceId")?;
                println!("launch: {id}");
                return Ok(Builder {
                    id: id.to_string(),
                    state: "pending".into(),
                    itype: offer.itype.clone(),
                    zone: offer.zone.clone(),
                    spot,
                    os: Some(launch.os),
                    purpose: launch.purpose.to_string(),
                    launched_at: clock::now(),
                    expires_at: Some(clock::now() + u64::from(launch.lifetime_minutes) * 60),
                    memory_gib: offer.memory_gib,
                    image: launch.image.id.clone(),
                    reusable: launch.reusable,
                    desktop: launch.desktop,
                    hardware: launch.hardware,
                });
            }
            Err(Some(error)) if error.kind == ErrorKind::Capacity => {
                println!("launch: no capacity: {error}");
                last_error = Some(error);
            }
            Err(Some(error)) => return Err(error.into()),
            Err(None) => bail!("run-instances was not attempted"),
        }
    }
    Err(last_error.map_or_else(|| anyhow::anyhow!("no launch attempt"), anyhow::Error::from))
}

/// The state of one project instance (`None` when it is not a project instance).
pub fn state(ctx: &Ctx, id: &str) -> anyhow::Result<Option<(String, String)>> {
    let value = ctx.aws.json(["ec2", "describe-instances", "--instance-ids", id])?;
    let instance = array_at(&value, "/Reservations")
        .iter()
        .flat_map(|r| array_at(r, "/Instances"))
        .find(|i| tags::is_project(i));
    Ok(instance.map(|i| {
        let name = str_at(i, "/State/Name").unwrap_or("").to_string();
        let reason = str_at(i, "/StateReason/Message").unwrap_or("").to_string();
        (name, reason)
    }))
}

/// Waits until SSM reports the instance online; returns the time waited.
pub fn wait_online(ctx: &Ctx, id: &str, timeout: Duration) -> anyhow::Result<Duration> {
    let started = Instant::now();
    let filter = format!("Key=InstanceIds,Values={id}");
    loop {
        let info = ctx.aws.json(["ssm", "describe-instance-information", "--filters", &filter])?;
        if str_at(&info, "/InstanceInformationList/0/PingStatus") == Some("Online") {
            return Ok(started.elapsed());
        }
        if let Some((state, reason)) = state(ctx, id)?
            && !matches!(state.as_str(), "pending" | "running")
        {
            bail!("{id} is {state} before SSM came online ({reason})");
        }
        if started.elapsed() > timeout {
            bail!("{id}: SSM not online after {} s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_secs(10));
    }
}

/// How long a new desktop builder may take from SSM's first contact to its user's desktop
/// session (the restart for the auto-logon, the logon, the first start of the shell).
const DESKTOP_WAIT: Duration = Duration::from_secs(15 * 60);

/// SSM's execution timeout of one desktop probe; the probe itself waits two minutes.
const DESKTOP_PROBE_SECS: u64 = 4 * 60;

/// Waits until the standard user of a new desktop builder is logged on to its desktop. The
/// builder restarts once after its first boot, and SSM may report it online before that, so a
/// probe can be cut off by the restart: probes are sent again until one finds the session or
/// [`DESKTOP_WAIT`] has passed.
pub fn wait_desktop(ctx: &Ctx, builder: &Builder) -> anyhow::Result<Duration> {
    let started = Instant::now();
    let script = scripts::desktop_probe();
    loop {
        wait_online(ctx, &builder.id, DESKTOP_WAIT)?;
        let command = send(
            ctx,
            builder,
            Os::Windows,
            &script,
            DESKTOP_PROBE_SECS,
            "console remote desktop probe",
        )?;
        match follow(ctx, builder, &command, &mut std::io::sink())? {
            Outcome::Finished { status, code } if status == "Success" && code == 0 => {
                return Ok(started.elapsed());
            }
            // The probe's status for a failed setup (the auto-logon, or a GPU builder's driver);
            // its output, in the log group, says why.
            Outcome::Finished { code: 2, .. } => {
                bail!(
                    "{}: the setup of the desktop builder failed (the auto-logon, or a GPU \
                     builder's driver; the desktop probe's output says which)",
                    builder.id
                )
            }
            Outcome::Lost(reason) => bail!("desktop builder {} lost: {reason}", builder.id),
            other => {
                if started.elapsed() > DESKTOP_WAIT {
                    bail!(
                        "{}: no desktop session after {} minutes ({other:?})",
                        builder.id,
                        DESKTOP_WAIT.as_secs() / 60
                    );
                }
                println!("desktop: not ready yet ({other:?}); probing again");
                std::thread::sleep(Duration::from_secs(15));
            }
        }
    }
}

/// Terminates project instances. Each ID is checked for `Project=console` first.
pub fn terminate(ctx: &Ctx, ids: &[String]) -> anyhow::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let mut args = vec!["ec2", "describe-instances", "--instance-ids"];
    args.extend(ids.iter().map(String::as_str));
    let known: Vec<String> =
        parse_instances(&ctx.aws.json(args)?).into_iter().map(|b| b.id).collect();
    for id in ids {
        if !known.contains(id) {
            bail!("{id} does not carry Project={}; not terminating it", tags::PROJECT);
        }
    }
    let mut args = vec!["ec2", "terminate-instances", "--instance-ids"];
    args.extend(ids.iter().map(String::as_str));
    ctx.aws.json(args)?;
    Ok(())
}

/// Retires a builder: tags it `ConsoleReuse=no`, so that no later run takes it (it then powers
/// itself off when idle, or `sweep` ends it). For a builder whose disk is nearly full: the
/// builder frees no space of its own (SYSTEM never deletes what a run could write).
pub fn retire(ctx: &Ctx, id: &str) -> anyhow::Result<()> {
    let tag = format!("Key={},Value=no", tags::REUSE_KEY);
    ctx.aws.json(["ec2", "create-tags", "--resources", id, "--tags", &tag])?;
    Ok(())
}

/// Whether a job's output reports its builder's disk as nearly full (see
/// [`scripts::BUILDER_FULL`]).
pub fn reports_full(output: &str) -> bool {
    output.lines().any(|line| line.trim_start().starts_with(scripts::BUILDER_FULL))
}

/// The reason a job's output gives for losing its builder to a spot interruption (see
/// [`scripts::BUILDER_LOST`]), if it gives one. A run could print the line itself; that costs
/// it no more than one retry on a new builder.
pub fn reports_lost(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|line| line.trim_start().strip_prefix(scripts::BUILDER_LOST))
        .map(|rest| rest.trim().to_string())
}

/// Sends `script` through SSM; returns the command ID.
pub fn send(
    ctx: &Ctx,
    builder: &Builder,
    os: Os,
    script: &str,
    timeout_secs: u64,
    comment: &str,
) -> anyhow::Result<String> {
    let parameters = json!({
        "commands": script.lines().collect::<Vec<_>>(),
        "executionTimeout": [timeout_secs.to_string()],
    });
    let parameters = ArgFile::new(&parameters.to_string())?;
    let output = format!("CloudWatchOutputEnabled=true,CloudWatchLogGroupName={LOG_GROUP}");
    let value = ctx.aws.json([
        "ssm",
        "send-command",
        "--instance-ids",
        &builder.id,
        "--document-name",
        os.ssm_document(),
        "--parameters",
        &parameters.uri(),
        "--timeout-seconds",
        "600",
        "--cloud-watch-output-config",
        &output,
        "--comment",
        comment,
    ])?;
    Ok(str_at(&value, "/Command/CommandId").context("no CommandId")?.to_string())
}

/// How a command ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The command ran to an end: its SSM status and exit code.
    Finished {
        /// SSM status (`Success`, `Failed`, `TimedOut`, `Cancelled`).
        status: String,
        /// The script's exit code (-1 when it did not run).
        code: i32,
    },
    /// The builder went away (spot interruption, idle shutdown race, or termination).
    Lost(String),
    /// AWS could not be reached for [`FOLLOW_GIVE_UP`]: the command was cancelled as far as
    /// that was possible and may still be running, so its lease must be left to expire.
    Abandoned(String),
}

impl Outcome {
    /// Whether the run may give its lease back: not when the command may still be running.
    pub fn releases_lease(&self) -> bool {
        !matches!(self, Outcome::Abandoned(_))
    }
}

/// `follow` gives up after this long without one successful AWS call.
pub const FOLLOW_GIVE_UP: Duration = Duration::from_secs(5 * 60);

/// SSM invocation statuses after which nothing changes.
fn terminal(status: &str) -> bool {
    matches!(status, "Success" | "Failed" | "TimedOut" | "Cancelled")
}

/// An expired session is passed up; any other failure is transient: warned about, `None`.
fn tolerate<T>(result: anyhow::Result<T>, what: &str) -> anyhow::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if super::aws::is_expired(&error) => Err(error),
        Err(error) => {
            eprintln!("warning: {what} failed (will retry): {error:#}");
            Ok(None)
        }
    }
}

/// The SSM invocation (`Null` while SSM does not know it yet).
fn invocation(ctx: &Ctx, command_id: &str, instance: &str) -> anyhow::Result<Value> {
    let args =
        ["ssm", "get-command-invocation", "--command-id", command_id, "--instance-id", instance];
    match ctx.aws.json(args) {
        Ok(value) => Ok(value),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(Value::Null),
        Err(error) => Err(error.into()),
    }
}

/// Runs a short script (at most a few minutes, its output well under SSM's 24,000 characters)
/// and returns its standard output as SSM reports it (`get-command-invocation` of that command
/// on that instance), not as CloudWatch has it: every builder may write to the log group, but
/// only the instance's own agent reports a command's output. Fails unless the command succeeds
/// with exit code 0.
pub fn run_short(
    ctx: &Ctx,
    builder: &Builder,
    os: Os,
    script: &str,
    comment: &str,
) -> anyhow::Result<String> {
    let command = send(ctx, builder, os, script, 300, comment)?;
    let deadline = Instant::now() + Duration::from_secs(8 * 60);
    loop {
        std::thread::sleep(Duration::from_secs(3));
        let current = tolerate(invocation(ctx, &command, &builder.id), "reading the command")?;
        if let Some(current) = current {
            let status = str_at(&current, "/Status").unwrap_or("Pending");
            if terminal(status) {
                let code = current.get("ResponseCode").and_then(Value::as_i64).unwrap_or(-1);
                let output = str_at(&current, "/StandardOutputContent").unwrap_or("").to_string();
                if status != "Success" || code != 0 {
                    bail!("{comment}: {status}, exit code {code}: {}", output.trim());
                }
                return Ok(output);
            }
        }
        if Instant::now() > deadline {
            bail!("{comment}: no result after 8 minutes");
        }
    }
}

/// Follows a command: prints its output as it arrives (and writes it to `log`), and returns
/// when it ends, when the builder goes away, or when AWS has been unreachable for
/// [`FOLLOW_GIVE_UP`] (then it cancels the command first).
pub fn follow(
    ctx: &Ctx,
    builder: &Builder,
    command_id: &str,
    log: &mut dyn std::io::Write,
) -> anyhow::Result<Outcome> {
    let mut streams = LogStreams::new(command_id, &builder.id);
    let mut last_state_check = Instant::now();
    let mut last_ok = Instant::now();
    loop {
        if streams.poll_tolerant(ctx, log)?.is_some() {
            last_ok = Instant::now();
        }
        let current = tolerate(invocation(ctx, command_id, &builder.id), "reading the command")?;
        if let Some(current) = current {
            last_ok = Instant::now();
            let status = str_at(&current, "/Status").unwrap_or("Pending").to_string();
            if terminal(&status) {
                streams.drain(ctx, log)?;
                let details = str_at(&current, "/StatusDetails").unwrap_or("");
                let code = current.get("ResponseCode").and_then(Value::as_i64).unwrap_or(-1);
                if status != "Success" && code == -1 {
                    let now = tolerate(state(ctx, &builder.id), "reading the builder")?.flatten();
                    if let Some((state, reason)) = now
                        && state != "running"
                    {
                        return Ok(Outcome::Lost(format!("{state}: {reason}")));
                    }
                    if matches!(details, "Undeliverable" | "Terminated" | "DeliveryTimedOut") {
                        return Ok(Outcome::Lost(details.to_string()));
                    }
                }
                let code = i32::try_from(code).unwrap_or(-1);
                return Ok(Outcome::Finished { status, code });
            }
        }
        if last_state_check.elapsed() > Duration::from_secs(30) {
            last_state_check = Instant::now();
            if let Some(now) = tolerate(state(ctx, &builder.id), "reading the builder")? {
                last_ok = Instant::now();
                if let Some((state, reason)) = now
                    && state != "running"
                {
                    streams.drain(ctx, log)?;
                    return Ok(Outcome::Lost(format!("{state}: {reason}")));
                }
            }
        }
        if last_ok.elapsed() >= FOLLOW_GIVE_UP {
            let cancelled = ctx.aws.json([
                "ssm",
                "cancel-command",
                "--command-id",
                command_id,
                "--instance-ids",
                &builder.id,
            ]);
            let note = match cancelled {
                Ok(_) => "cancelled the command",
                Err(_) => "could not cancel the command either",
            };
            return Ok(Outcome::Abandoned(format!(
                "no AWS call succeeded for {} minutes; {note}",
                FOLLOW_GIVE_UP.as_secs() / 60
            )));
        }
        std::thread::sleep(Duration::from_secs(4));
    }
}

/// The CloudWatch log streams of one command invocation (stdout and stderr).
struct LogStreams {
    prefix: String,
    streams: Vec<(String, Option<String>)>,
}

impl LogStreams {
    fn new(command_id: &str, instance: &str) -> LogStreams {
        LogStreams { prefix: format!("{command_id}/{instance}/"), streams: Vec::new() }
    }

    /// Prints the events that arrived since the last poll.
    fn poll(&mut self, ctx: &Ctx, log: &mut dyn std::io::Write) -> anyhow::Result<usize> {
        let found = ctx.aws.json([
            "logs",
            "describe-log-streams",
            "--log-group-name",
            LOG_GROUP,
            "--log-stream-name-prefix",
            &self.prefix,
        ])?;
        for stream in array_at(&found, "/logStreams") {
            if let Some(name) = str_at(stream, "/logStreamName")
                && !self.streams.iter().any(|(known, _)| known == name)
            {
                self.streams.push((name.to_string(), None));
            }
        }
        let mut printed = 0;
        for (name, token) in &mut self.streams {
            loop {
                let mut args = vec![
                    "logs",
                    "get-log-events",
                    "--log-group-name",
                    LOG_GROUP,
                    "--log-stream-name",
                    name.as_str(),
                    "--start-from-head",
                ];
                if let Some(token) = token.as_deref() {
                    args.extend(["--next-token", token]);
                }
                let page = ctx.aws.json(args)?;
                let events = array_at(&page, "/events");
                let mut out = std::io::stdout().lock();
                for event in events {
                    let message = str_at(event, "/message").unwrap_or("");
                    let line = if message.ends_with('\n') {
                        message.to_string()
                    } else {
                        format!("{message}\n")
                    };
                    out.write_all(line.as_bytes())?;
                    log.write_all(line.as_bytes())?;
                }
                out.flush()?;
                printed += events.len();
                let next = str_at(&page, "/nextForwardToken").map(str::to_string);
                let done = events.is_empty() || next == *token;
                *token = next;
                if done {
                    break;
                }
            }
        }
        Ok(printed)
    }

    /// [`LogStreams::poll`], but a failed poll only warns (`None`): the output is fetched again
    /// from the same position next time, and the command's status decides the outcome. An
    /// expired SSO session still stops everything.
    fn poll_tolerant(
        &mut self,
        ctx: &Ctx,
        log: &mut dyn std::io::Write,
    ) -> anyhow::Result<Option<usize>> {
        tolerate(self.poll(ctx, log), "fetching the command output")
    }

    /// Polls until the output has stopped arriving (CloudWatch lags the command's end).
    fn drain(&mut self, ctx: &Ctx, log: &mut dyn std::io::Write) -> anyhow::Result<()> {
        let started = Instant::now();
        let mut quiet = 0;
        while quiet < 2 && started.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_secs(4));
            if self.poll_tolerant(ctx, log)? == Some(0) && !self.streams.is_empty() {
                quiet += 1;
            } else {
                quiet = 0;
            }
        }
        Ok(())
    }
}

/// Arguments for `cargo xtask remote launch`.
#[derive(clap::Args, Debug)]
pub struct LaunchArgs {
    /// OS of the builder.
    #[arg(long, value_enum)]
    os: Os,
    /// Apply the Windows GPUI memory floor (32 GiB).
    #[arg(long)]
    gpui: bool,
    /// Lifetime in minutes: the builder powers itself off (and is terminated) by then.
    #[arg(long, default_value_t = scripts::MAX_LIFETIME_MINUTES,
          value_parser = clap::value_parser!(u32).range(i64::from(scripts::MIN_LIFETIME_MINUTES)..=i64::from(scripts::MAX_LIFETIME_MINUTES)))]
    lifetime: u32,
    /// `Purpose` tag (a work-package ID); default `builder`.
    #[arg(long, value_name = "WP")]
    wp: Option<String>,
    /// Wait until SSM reports the builder online and print the boot-to-ready time.
    #[arg(long)]
    wait: bool,
}

/// Runs `cargo xtask remote launch`: an idle builder, kept only by its own timers (and
/// terminated by `sweep`, which treats a builder without a lease as idle).
pub fn launch_command(ctx: &Ctx, args: LaunchArgs) -> anyhow::Result<()> {
    let purpose = args.wp.as_deref().unwrap_or("builder");
    if !tags::valid_purpose(purpose) {
        bail!("--wp: letters, digits, and '-' only");
    }
    let infra = Infra::lookup(ctx)?;
    let image = ami::current(ctx, args.os)?.with_context(|| {
        format!("no image for {0}; run `cargo xtask remote ami build --os {0}`", args.os.name())
    })?;
    let launch_spec = Launch {
        os: args.os,
        gpui: args.gpui,
        image: &image,
        purpose,
        lifetime_minutes: args.lifetime,
        // A pre-warmed Windows builder is there to be shared.
        reusable: args.os.reuses_builders(),
        desktop: false,
        spot: true,
        instance_type: None,
        scratch_gib: None,
        hardware: Hardware::Standard,
        gpu_driver: None,
    };
    let started = Instant::now();
    let builder = launch(ctx, &infra, &launch_spec)?;
    println!(
        "launched {} ({}, {}), self-destructs by {}",
        builder.id,
        builder.itype,
        if builder.spot { "spot" } else { "on-demand" },
        builder.expires_at.map(clock::format_utc).unwrap_or_default()
    );
    if args.wait {
        wait_online(ctx, &builder.id, Duration::from_secs(20 * 60))?;
        println!("ready: SSM online {} s after the launch request", started.elapsed().as_secs());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> ami::Image {
        ami::Image {
            id: "ami-1".into(),
            name: "console-linux-arm64-x".into(),
            os: Some(Os::LinuxArm64),
            kind: ami::ImageKind::Plain,
            created_at: 0,
            state: "available".into(),
            root_device: "/dev/sda1".into(),
            snapshots: vec![],
        }
    }

    fn offer() -> Offer {
        Offer {
            itype: "c7g.4xlarge".into(),
            zone: "z-a".into(),
            price: 0.07,
            vcpus: 16,
            memory_gib: 32,
        }
    }

    #[test]
    fn a_reference_type_keeps_only_its_offers_and_never_falls_back() {
        let offers = vec![
            Offer { itype: "c7g.4xlarge".into(), zone: "z-a".into(), ..offer() },
            Offer { itype: "m7g.4xlarge".into(), zone: "z-a".into(), ..offer() },
            Offer { itype: "c7g.4xlarge".into(), zone: "z-b".into(), ..offer() },
        ];
        let all = restrict_to_type(offers.clone(), None).unwrap();
        assert_eq!(all.len(), 3);
        let only = restrict_to_type(offers.clone(), Some("c7g.4xlarge")).unwrap();
        assert_eq!(only.iter().map(|o| o.zone.as_str()).collect::<Vec<_>>(), ["z-a", "z-b"]);
        assert!(only.iter().all(|o| o.itype == "c7g.4xlarge"));
        let error = restrict_to_type(offers, Some("c8g.4xlarge")).unwrap_err();
        assert!(error.contains("c8g.4xlarge"), "{error}");
    }

    fn launch_spec(image: &ami::Image, reusable: bool) -> Launch<'_> {
        Launch {
            os: Os::LinuxArm64,
            gpui: false,
            image,
            purpose: "M0-03",
            lifetime_minutes: 10,
            reusable,
            desktop: false,
            spot: true,
            instance_type: None,
            scratch_gib: None,
            hardware: Hardware::Standard,
            gpu_driver: None,
        }
    }

    #[test]
    fn only_a_reusable_desktop_builder_is_tagged_desktop() {
        let image = image();
        let mut launch = launch_spec(&image, true);
        assert_eq!(reuse_tag(&launch), "serial");
        launch.desktop = true;
        assert_eq!(reuse_tag(&launch), "desktop");
        // A fresh machine has a desktop for its user but is never taken by another run.
        launch.reusable = false;
        assert_eq!(reuse_tag(&launch), "no");
    }

    #[test]
    fn runs_try_spot_offers_first_and_bakes_launch_on_demand_only() {
        let offers: Vec<Offer> =
            (0..8).map(|i| Offer { itype: format!("c7g.{i}xlarge"), ..offer() }).collect();
        let run = market_attempts(&offers, &offers[0], true, Hardware::Standard);
        assert_eq!(run.len(), SPOT_ATTEMPTS + 1);
        assert!(run[..SPOT_ATTEMPTS].iter().all(|(_, spot)| *spot));
        assert_eq!(
            run.last().map(|(o, spot)| (o.itype.as_str(), *spot)),
            Some(("c7g.0xlarge", false))
        );
        let bake = market_attempts(&offers, &offers[0], false, Hardware::Standard);
        assert_eq!(
            bake.iter().map(|(o, spot)| (o.itype.as_str(), *spot)).collect::<Vec<_>>(),
            [("c7g.0xlarge", false)]
        );
    }

    /// GPU and bare-metal capacity is often missing in a zone (on 2026-11-22 every spot offer of
    /// g4dn, g5, and g6 in eu-north-1 was, and on demand g4dn only in one zone): every offer on
    /// spot, then every offer on demand.
    #[test]
    fn gpu_and_bare_metal_launches_try_every_offer_on_spot_then_on_demand() {
        let offers: Vec<Offer> = ["a", "b", "c"]
            .into_iter()
            .flat_map(|zone| {
                ["g4dn.2xlarge", "g6.2xlarge", "g5.2xlarge"].map(|itype| Offer {
                    itype: itype.into(),
                    zone: zone.into(),
                    ..offer()
                })
            })
            .collect();
        for hardware in [Hardware::Gpu, Hardware::Metal] {
            let attempts = market_attempts(&offers, &offers[0], true, hardware);
            assert_eq!(attempts.len(), 2 * offers.len());
            assert!(attempts[..offers.len()].iter().all(|(_, spot)| *spot));
            assert!(attempts[offers.len()..].iter().all(|(_, spot)| !*spot));
            let on_demand: Vec<&str> =
                attempts[offers.len()..].iter().map(|(o, _)| o.zone.as_str()).collect();
            assert!(on_demand.contains(&"b") && on_demand.contains(&"c"), "every zone");
            let without_spot = market_attempts(&offers, &offers[0], false, hardware);
            assert!(without_spot.iter().all(|(_, spot)| !*spot));
            assert_eq!(without_spot.len(), offers.len());
        }
    }

    #[test]
    fn launches_terminate_on_shutdown_require_imdsv2_and_tag_everything() {
        let image = image();
        let launch = launch_spec(&image, false);
        let request = run_instances_request(&launch, &offer(), "subnet-1", "sg-1", "role", true, 0);
        assert_eq!(request["InstanceInitiatedShutdownBehavior"], "terminate");
        assert_eq!(request["MetadataOptions"]["HttpTokens"], "required");
        assert_eq!(request["MetadataOptions"]["InstanceMetadataTags"], "enabled");
        assert_eq!(request["SecurityGroupIds"], json!(["sg-1"]));
        assert!(request.get("KeyName").is_none());
        let disks = request["BlockDeviceMappings"].as_array().unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0]["Ebs"]["DeleteOnTermination"], true);
        assert_eq!(disks[0]["Ebs"]["VolumeType"], "gp3");
        assert_eq!(request["InstanceMarketOptions"]["MarketType"], "spot");
        let specs = request["TagSpecifications"].as_array().unwrap();
        let types: Vec<&str> = specs.iter().map(|s| s["ResourceType"].as_str().unwrap()).collect();
        assert_eq!(types, ["instance", "volume", "network-interface", "spot-instances-request"]);
        let tags = specs[0]["Tags"].to_string();
        for needle in [
            r#"{"Key":"Project","Value":"console"}"#,
            r#"{"Key":"Owner","Value":"console-orchestrator"}"#,
            r#"{"Key":"Purpose","Value":"M0-03"}"#,
            r#"{"Key":"ExpiresAt","Value":"1970-01-01T00:10:00Z"}"#,
            r#"{"Key":"ConsoleOs","Value":"linux-arm64"}"#,
            r#"{"Key":"ConsoleMemGiB","Value":"32"}"#,
            r#"{"Key":"ConsoleReuse","Value":"no"}"#,
        ] {
            assert!(tags.contains(needle), "{needle} in {tags}");
        }
        let on_demand = run_instances_request(&launch, &offer(), "s", "g", "r", false, 0);
        assert!(on_demand.get("InstanceMarketOptions").is_none());
        assert_eq!(on_demand["TagSpecifications"].as_array().unwrap().len(), 3);
        let shared =
            run_instances_request(&launch_spec(&image, true), &offer(), "s", "g", "r", false, 0);
        assert!(
            shared["TagSpecifications"][0]["Tags"]
                .to_string()
                .contains(r#"{"Key":"ConsoleReuse","Value":"serial"}"#)
        );
        let desktop = Launch { desktop: true, ..launch_spec(&image, true) };
        let desktop = run_instances_request(&desktop, &offer(), "s", "g", "r", false, 0);
        assert!(
            desktop["TagSpecifications"][0]["Tags"]
                .to_string()
                .contains(r#"{"Key":"ConsoleReuse","Value":"desktop"}"#)
        );
    }

    /// `remote run --scratch-volume`: a second gp3 volume, empty (no snapshot), deleted with the
    /// instance, and tagged by the request's `volume` specification like the root volume.
    #[test]
    fn a_scratch_volume_is_empty_gp3_deleted_with_the_instance_and_tagged() {
        let image = image();
        let launch = Launch { scratch_gib: Some(20), ..launch_spec(&image, false) };
        let request = run_instances_request(&launch, &offer(), "s", "g", "r", true, 0);
        let disks = request["BlockDeviceMappings"].as_array().unwrap();
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0]["DeviceName"], "/dev/sda1");
        assert_eq!(disks[1]["DeviceName"], scratch_device(Os::LinuxArm64));
        assert_eq!(
            disks[1]["Ebs"],
            json!({"VolumeSize": 20, "VolumeType": "gp3", "DeleteOnTermination": true})
        );
        assert!(disks[1]["Ebs"].get("SnapshotId").is_none(), "never restored from a snapshot");
        let specs = request["TagSpecifications"].as_array().unwrap();
        let volume = specs.iter().find(|spec| spec["ResourceType"] == "volume").unwrap();
        assert!(volume["Tags"].to_string().contains(r#"{"Key":"Project","Value":"console"}"#));
        assert_ne!(scratch_device(Os::Windows), scratch_device(Os::LinuxArm64));
        let without =
            run_instances_request(&launch_spec(&image, false), &offer(), "s", "g", "r", true, 0);
        assert_eq!(without["BlockDeviceMappings"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_launch_that_finds_the_limit_exceeded_afterwards_withdraws() {
        // The new builder is counted: six of six is fine, seven of six means another launch
        // got past an expired lock.
        assert!(check_count_after_launch(6, 6).is_ok());
        assert!(check_count_after_launch(1, 6).is_ok());
        let refused = check_count_after_launch(7, 6).unwrap_err();
        assert!(refused.contains("more than the limit of 6"), "{refused}");
    }

    #[test]
    fn launches_stop_at_the_builder_limit() {
        assert!(check_capacity(0, 6).is_ok());
        assert!(check_capacity(5, 6).is_ok());
        let refused = check_capacity(6, 6).unwrap_err();
        assert!(refused.contains("6 Console builders are already running"), "{refused}");
        assert!(refused.contains("max_builders"), "{refused}");
        assert!(check_capacity(9, 6).is_err());
        assert!(check_capacity(1, 1).is_err());
    }

    fn builder(id: &str, os: Os, purpose: &str, launched: u64, expires: u64, gib: u64) -> Builder {
        Builder {
            id: id.into(),
            state: "running".into(),
            itype: "c6i.2xlarge".into(),
            zone: "z".into(),
            spot: true,
            os: Some(os),
            purpose: purpose.into(),
            launched_at: launched,
            expires_at: Some(expires),
            memory_gib: gib,
            image: "ami-current".into(),
            reusable: true,
            desktop: false,
            hardware: Hardware::Standard,
        }
    }

    #[test]
    fn warm_builders_must_be_shareable_and_match_the_os_kind_image_floor_and_lifetime() {
        let mut outdated = builder("outdated", Os::Windows, "builder", 60, 20_000, 32);
        outdated.image = "ami-older".into();
        let mut exclusive = builder("exclusive", Os::Windows, "builder", 70, 20_000, 32);
        exclusive.reusable = false;
        let mut desktop = builder("desktop", Os::Windows, "builder", 80, 20_000, 32);
        desktop.desktop = true;
        let mut nested = builder("nested", Os::Windows, "builder", 90, 20_000, 32);
        nested.hardware = Hardware::Nested;
        let all = vec![
            builder("old", Os::Windows, "builder", 10, 20_000, 16),
            builder("new", Os::Windows, "M1-02", 20, 20_000, 32),
            builder("bake", Os::Windows, "ami", 30, 20_000, 32),
            builder("linux", Os::LinuxArm64, "builder", 40, 20_000, 32),
            builder("dying", Os::Windows, "builder", 50, 1_000, 32),
            outdated,
            exclusive,
            desktop,
            nested,
        ];
        let ids = |list: Vec<Builder>| list.into_iter().map(|b| b.id).collect::<Vec<_>>();
        let image = "ami-current";
        let standard = Hardware::Standard;
        assert_eq!(
            ids(warm(&all, Os::Windows, false, standard, image, 16, 0, 3600)),
            ["new", "old"]
        );
        assert_eq!(ids(warm(&all, Os::Windows, false, standard, image, 32, 0, 3600)), ["new"]);
        assert!(warm(&all, Os::Windows, false, standard, image, 16, 17_000, 3600).is_empty());
        assert_eq!(
            ids(warm(&all, Os::Windows, false, standard, "ami-older", 16, 0, 3600)),
            ["outdated"]
        );
        // A desktop run takes only a desktop builder, and no other run takes one.
        assert_eq!(ids(warm(&all, Os::Windows, true, standard, image, 16, 0, 3600)), ["desktop"]);
        // A WSL run takes only a builder with nested virtualization, and no other run takes one.
        let nested = Hardware::Nested;
        assert_eq!(ids(warm(&all, Os::Windows, false, nested, image, 16, 0, 3600)), ["nested"]);
    }

    #[test]
    fn a_wsl_builder_is_launched_with_nested_virtualization_and_tagged_with_its_hardware() {
        let image = image();
        let nested = Launch {
            os: Os::Windows,
            hardware: Hardware::Nested,
            reusable: true,
            ..launch_spec(&image, true)
        };
        let request = run_instances_request(&nested, &offer(), "s", "g", "r", true, 0);
        assert_eq!(request["CpuOptions"], json!({"NestedVirtualization": "enabled"}));
        assert!(
            request["TagSpecifications"][0]["Tags"]
                .to_string()
                .contains(r#"{"Key":"ConsoleHardware","Value":"nested"}"#)
        );
        // No other launch asks for it: EC2 refuses it on types without nested virtualization,
        // and bare metal needs none.
        for hardware in [Hardware::Standard, Hardware::Metal, Hardware::Gpu] {
            let other = Launch { hardware, ..launch_spec(&image, false) };
            let request = run_instances_request(&other, &offer(), "s", "g", "r", true, 0);
            assert!(request.get("CpuOptions").is_none(), "{hardware:?}");
            assert!(request["TagSpecifications"][0]["Tags"].to_string().contains(&format!(
                r#"{{"Key":"ConsoleHardware","Value":"{}"}}"#,
                hardware.name()
            )));
        }
        let parsed = parse_instances(&json!({"Reservations": [{"Instances": [
            {"InstanceId": "i-1", "State": {"Name": "running"},
             "Tags": [{"Key": "Project", "Value": "console"},
                      {"Key": "ConsoleHardware", "Value": "nested"}]},
            {"InstanceId": "i-2", "State": {"Name": "running"},
             "Tags": [{"Key": "Project", "Value": "console"}]}
        ]}]}));
        assert_eq!(parsed[0].hardware, Hardware::Nested);
        assert_eq!(parsed[1].hardware, Hardware::Standard, "an older, untagged builder");
    }

    #[test]
    fn bare_metal_and_gpu_builders_take_at_most_their_daily_lifetime() {
        assert_eq!(Hardware::Metal.daily_minutes(), Some(240));
        assert_eq!(Hardware::Gpu.daily_minutes(), Some(180));
        assert_eq!(Hardware::Standard.daily_minutes(), None);
        assert_eq!(Hardware::Nested.daily_minutes(), None);
        assert_eq!(ledger_day(1_794_769_445), "2026-11-15");
        assert_eq!(ledger_prefix(Hardware::Metal, "2026-11-15"), "leases/metal-2026-11-15/");
        assert_eq!(ledger_prefix(Hardware::Gpu, "2026-11-15"), "leases/gpu-2026-11-15/");
        let metal = Hardware::Metal;
        assert!(check_daily_budget(metal, 240, 0, 75).is_ok());
        assert!(check_daily_budget(metal, 240, 165, 75).is_ok());
        let refused = check_daily_budget(metal, 240, 166, 75).unwrap_err();
        assert!(refused.contains("metal builders have used 166 of 240 minutes"), "{refused}");
        assert!(check_daily_budget(metal, 240, 0, 241).is_err());
        let gpu = check_daily_budget(Hardware::Gpu, 180, 100, 90).unwrap_err();
        assert!(gpu.contains("gpu builders have used 100 of 180 minutes"), "{gpu}");
        // The records of the day and hardware, read back from the bucket; an unreadable one
        // counts as a whole day.
        let store = crate::remote::lease::tests::Fake::default();
        let prefix = ledger_prefix(metal, "2026-11-15");
        lease::Store::create(&store, &format!("{prefix}i-1"), r#"{"minutes":75}"#).unwrap();
        lease::Store::create(&store, &format!("{prefix}i-2"), r#"{"minutes":45}"#).unwrap();
        lease::Store::create(&store, "leases/metal-2026-11-14/i-0", r#"{"minutes":200}"#).unwrap();
        lease::Store::create(&store, "leases/gpu-2026-11-15/i-9", r#"{"minutes":90}"#).unwrap();
        assert_eq!(daily_charged(&store, metal, 240, "2026-11-15").unwrap(), 120);
        assert_eq!(daily_charged(&store, Hardware::Gpu, 180, "2026-11-15").unwrap(), 90);
        lease::Store::create(&store, &format!("{prefix}i-3"), "damaged").unwrap();
        assert_eq!(daily_charged(&store, metal, 240, "2026-11-15").unwrap(), 360);
    }

    #[test]
    fn a_gpu_builders_user_data_installs_the_pinned_driver_before_the_desktop_restart() {
        let image = image();
        let driver = scripts::GpuDriver {
            url: "s3://b/bundles/nvidia/x.exe",
            region: "r",
            size: 9,
            sha256: "ab",
        };
        let gpu = Launch {
            os: Os::Windows,
            desktop: true,
            hardware: Hardware::Gpu,
            gpu_driver: Some(&driver),
            ..launch_spec(&image, false)
        };
        let data = scripts::user_data(gpu.os, gpu.desktop, gpu.gpu_driver);
        let install = data.find("s3 cp 's3://b/bundles/nvidia/x.exe'").unwrap();
        assert!(install < data.find("[ConsoleAutoLogon]::StoreSecret").unwrap());
        assert!(data.contains("if ($size -ne 9)"));
        assert!(data.contains("$signature.Status -ne 'Valid'"));
        assert!(data.contains("O=NVIDIA Corporation"));
        assert!(data.contains("-ArgumentList @('-s', '-noreboot')"));
        assert!(!scripts::user_data(Os::Windows, true, None).contains("nvidia"));
    }

    #[test]
    fn only_project_instances_are_parsed() {
        let value = json!({"Reservations": [{"Instances": [
            {"InstanceId": "i-ours", "State": {"Name": "running"}, "InstanceType": "c7g.4xlarge",
             "Placement": {"AvailabilityZone": "z-a"}, "InstanceLifecycle": "spot",
             "LaunchTime": "2026-11-15T19:04:05+00:00", "ImageId": "ami-1",
             "Tags": [{"Key": "Project", "Value": "console"},
                      {"Key": "ConsoleOs", "Value": "linux-arm64"},
                      {"Key": "ExpiresAt", "Value": "2026-11-15T22:04:05Z"},
                      {"Key": "ConsoleMemGiB", "Value": "32"},
                      {"Key": "ConsoleReuse", "Value": "desktop"}]},
            {"InstanceId": "i-theirs", "State": {"Name": "running"}, "Tags": []}
        ]}]});
        let parsed = parse_instances(&value);
        assert_eq!(parsed.len(), 1);
        let b = &parsed[0];
        assert_eq!(
            (b.id.as_str(), b.spot, b.os, b.memory_gib, b.reusable, b.image.as_str()),
            ("i-ours", true, Some(Os::LinuxArm64), 32, true, "ami-1")
        );
        assert!(b.desktop);
        assert_eq!(b.expires_at, Some(b.launched_at + 3 * 3600));
    }

    #[test]
    fn a_job_that_reports_a_nearly_full_disk_retires_its_builder() {
        let full = format!(
            "== cargo exited with 0\n{} 12.3 GiB free, less than 30 GiB\n",
            scripts::BUILDER_FULL
        );
        assert!(reports_full(&full));
        assert!(!reports_full("== cargo exited with 0\nnote: builder full of tests\n"));
    }

    #[test]
    fn a_job_that_reports_a_spot_interruption_lost_its_builder() {
        let lost = format!(
            "error: the job stopped without an exit code (result 0x00041306)\n{} spot interruption \
             {{\"action\":\"terminate\",\"time\":\"2026-11-18T18:41:44Z\"}}\n",
            scripts::BUILDER_LOST
        );
        assert_eq!(
            reports_lost(&lost).as_deref(),
            Some("spot interruption {\"action\":\"terminate\",\"time\":\"2026-11-18T18:41:44Z\"}")
        );
        assert_eq!(reports_lost("error: test run failed\n== cargo exited with 100\n"), None);
    }

    #[test]
    fn only_final_ssm_statuses_end_the_wait() {
        for status in ["Success", "Failed", "TimedOut", "Cancelled"] {
            assert!(terminal(status));
        }
        for status in ["Pending", "InProgress", "Delayed", "Cancelling"] {
            assert!(!terminal(status));
        }
    }

    #[test]
    fn transient_failures_are_tolerated_but_an_expired_session_stops_everything() {
        let failure = |kind| -> anyhow::Result<u32> {
            Err(super::super::aws::AwsError { kind, detail: "x".into() }.into())
        };
        assert_eq!(tolerate(Ok(7), "x").unwrap(), Some(7));
        assert_eq!(tolerate(failure(ErrorKind::Other), "x").unwrap(), None);
        assert_eq!(tolerate(failure(ErrorKind::Capacity), "x").unwrap(), None);
        assert!(tolerate(failure(ErrorKind::ExpiredToken), "x").is_err());
    }

    #[test]
    fn two_launches_cannot_hold_the_launch_lock_at_once() {
        let store = crate::remote::lease::tests::Fake::default();
        let first = take_launch_lock(&store, "launch-a", Duration::ZERO).unwrap();
        assert_eq!(first.key, "leases/launch-lock/0");
        let second = take_launch_lock(&store, "launch-b", Duration::ZERO);
        assert!(second.unwrap_err().to_string().contains("another launch holds"));
        assert!(lease::release(&store, &first).unwrap());
        assert!(take_launch_lock(&store, "launch-b", Duration::ZERO).is_ok());
    }

    #[test]
    fn the_builder_limit_counts_every_state_that_can_run() {
        assert_eq!(CAP_STATES, "pending,running,stopping,stopped");
    }

    #[test]
    fn an_abandoned_command_keeps_its_lease() {
        assert!(Outcome::Finished { status: "Success".into(), code: 0 }.releases_lease());
        assert!(Outcome::Lost("terminated".into()).releases_lease());
        assert!(!Outcome::Abandoned("no AWS".into()).releases_lease());
    }
}
