//! `remote status` (every live resource tagged `Project=console`, with age and estimated cost)
//! and `remote sweep` (remove what is billable and not needed, then verify).
//!
//! Costs are estimates: running instances at their current spot price, or for an on-demand
//! instance its on-demand price from the AWS Price List API (shared tenancy, the OS's licence
//! included), plus the public IPv4 address; storage at the approximate list prices below.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use anyhow::bail;
use serde_json::Value;

use super::aws::{AwsError, ErrorKind, array_at, is_expired, str_at};
use super::builder::{self, Builder};
use super::lease::{self, S3Store};
use super::prices::Hardware;
use super::{Ctx, LOG_GROUP, Os, SECURITY_GROUP, ami, clock, setup, tags};

/// Approximate list prices, USD (us-east-1; other regions differ by a few percent).
const GP3_GB_MONTH: f64 = 0.08;
const SNAPSHOT_GB_MONTH: f64 = 0.05;
const S3_GB_MONTH: f64 = 0.023;
const LOGS_GB_MONTH: f64 = 0.03;
const PUBLIC_IPV4_HOUR: f64 = 0.005;

/// Hours in a month, as AWS prices storage per GB-month.
const HOURS_PER_MONTH: f64 = 730.0;

/// A builder younger than this without a lease is still being set up, not idle.
const IDLE_GRACE_SECS: u64 = 5 * 60;

/// Instance states that still exist (and, except `shutting-down`, may cost money).
const LIVE_STATES: &str = "pending,running,stopping,stopped,shutting-down";

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Arguments for `cargo xtask remote sweep`.
#[derive(clap::Args, Debug)]
pub struct SweepArgs {
    /// Print what would be removed; change nothing.
    #[arg(long)]
    dry_run: bool,
    /// Terminate every builder, busy or not (the kill switch).
    #[arg(long)]
    all: bool,
}

/// The counts `sweep` must bring to zero.
#[derive(Debug, PartialEq, Eq)]
pub struct Counts {
    /// Instances in pending, running, stopping, stopped, or shutting-down.
    pub instances: usize,
    /// Volumes in state `available`.
    pub unattached_volumes: usize,
    /// Spot requests in state `open`.
    pub open_spot_requests: usize,
}

fn volumes(ctx: &Ctx) -> anyhow::Result<Vec<Value>> {
    let value = ctx.aws.json([
        "ec2",
        "describe-volumes",
        "--filters",
        &format!("Name=tag:Project,Values={}", tags::PROJECT),
    ])?;
    Ok(array_at(&value, "/Volumes").to_vec())
}

fn spot_requests(ctx: &Ctx) -> anyhow::Result<Vec<Value>> {
    let value = ctx.aws.json([
        "ec2",
        "describe-spot-instance-requests",
        "--filters",
        &format!("Name=tag:Project,Values={}", tags::PROJECT),
    ])?;
    Ok(array_at(&value, "/SpotInstanceRequests").to_vec())
}

fn snapshots(ctx: &Ctx) -> anyhow::Result<Vec<Value>> {
    let value = ctx.aws.json([
        "ec2",
        "describe-snapshots",
        "--owner-ids",
        "self",
        "--filters",
        &format!("Name=tag:Project,Values={}", tags::PROJECT),
    ])?;
    Ok(array_at(&value, "/Snapshots").to_vec())
}

/// Counts what `sweep` verifies.
pub fn counts(ctx: &Ctx) -> anyhow::Result<Counts> {
    let instances = builder::list(ctx, LIVE_STATES)?.len();
    let unattached_volumes =
        volumes(ctx)?.iter().filter(|v| str_at(v, "/State") == Some("available")).count();
    let open_spot_requests =
        spot_requests(ctx)?.iter().filter(|r| str_at(r, "/State") == Some("open")).count();
    Ok(Counts { instances, unattached_volumes, open_spot_requests })
}

/// The current spot price of a builder's type in its zone.
fn spot_price(ctx: &Ctx, b: &Builder) -> Option<f64> {
    let os = b.os?;
    let start = clock::format_utc(clock::now());
    let value = ctx
        .aws
        .json([
            "ec2",
            "describe-spot-price-history",
            "--start-time",
            &start,
            "--instance-types",
            &b.itype,
            "--availability-zone",
            &b.zone,
            "--product-descriptions",
            os.product_description(),
        ])
        .ok()?;
    str_at(&value, "/SpotPriceHistory/0/SpotPrice")?.parse().ok()
}

/// The region of the AWS Price List API's endpoint (it serves every region's prices).
const PRICING_REGION: &str = "us-east-1";

/// The Price List API's operating system of a builder.
fn pricing_os(os: Os) -> &'static str {
    if os.is_windows() { "Windows" } else { "Linux" }
}

/// The filters of a Price List query for the on-demand price of `itype` running `os` in
/// `region`: shared tenancy, the OS's licence included, no preinstalled software, and only
/// the product of a running instance (not a capacity reservation).
pub fn on_demand_filters(region: &str, os: Os, itype: &str) -> Vec<String> {
    [
        ("instanceType", itype),
        ("regionCode", region),
        ("operatingSystem", pricing_os(os)),
        ("tenancy", "Shared"),
        ("preInstalledSw", "NA"),
        ("licenseModel", "No License required"),
        ("capacitystatus", "Used"),
    ]
    .into_iter()
    .map(|(field, value)| format!("Type=TERM_MATCH,Field={field},Value={value}"))
    .collect()
}

/// The USD price per hour in a `get-products` answer: the first on-demand price dimension of
/// the first product (its price list entries are JSON documents in strings).
pub fn parse_on_demand(value: &Value) -> Option<f64> {
    let product: Value =
        serde_json::from_str(array_at(value, "/PriceList").first()?.as_str()?).ok()?;
    let term = product.pointer("/terms/OnDemand")?.as_object()?.values().next()?;
    let dimension = term.get("priceDimensions")?.as_object()?.values().next()?;
    str_at(dimension, "/pricePerUnit/USD")?.parse().ok()
}

/// The on-demand price per hour of a builder's type (the Price List API; `None` when it cannot
/// be read).
fn on_demand_price(ctx: &Ctx, b: &Builder) -> Option<f64> {
    let os = b.os?;
    let pricing = ctx.aws.in_region(PRICING_REGION);
    let mut args = vec!["pricing".to_string(), "get-products".into(), "--service-code".into()];
    args.push("AmazonEC2".into());
    args.push("--filters".into());
    args.extend(on_demand_filters(&ctx.region, os, &b.itype));
    args.extend(["--max-items".to_string(), "1".to_string()]);
    parse_on_demand(&pricing.json(&args).ok()?)
}

/// The kind of a builder as `status` shows it: its OS, `+desktop` for a desktop builder, and
/// its hardware unless standard (`windows+desktop+gpu`, `windows+nested`).
pub fn kind(b: &Builder) -> String {
    let mut kind = b.os.map_or_else(|| "?".to_string(), |os| os.name().to_string());
    if b.desktop {
        kind.push_str("+desktop");
    }
    if b.hardware != Hardware::Standard {
        kind.push('+');
        kind.push_str(b.hardware.name());
    }
    kind
}

/// Bytes and object count of the project bucket (`None` when it does not exist).
fn bucket_usage(ctx: &Ctx) -> anyhow::Result<Option<(f64, u64)>> {
    let result = ctx.aws.json([
        "s3api",
        "list-objects-v2",
        "--bucket",
        &ctx.bucket(),
        "--query",
        "{bytes: sum(not_null(Contents[].Size, `[]`)), count: length(not_null(Contents, `[]`))}",
    ]);
    match result {
        Ok(value) => Ok(Some((
            value.get("bytes").and_then(Value::as_f64).unwrap_or(0.0),
            value.get("count").and_then(Value::as_u64).unwrap_or(0),
        ))),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Runs `cargo xtask remote status`.
pub fn status(ctx: &Ctx) -> anyhow::Result<()> {
    let now = clock::now();
    let store = S3Store::new(&ctx.aws, ctx.bucket());
    let instances = builder::list(ctx, LIVE_STATES)?;
    let mut hourly = 0.0;
    println!("instances: {}", instances.len());
    for b in &instances {
        let runs = Holders::read(&store, &b.id, now)?.describe();
        let price = match (b.state.as_str(), b.spot) {
            ("running", true) => spot_price(ctx, b),
            ("running", false) => on_demand_price(ctx, b),
            _ => None,
        };
        if b.state == "running" {
            hourly += price.unwrap_or(0.0) + PUBLIC_IPV4_HOUR;
        }
        let cost = match (b.state.as_str(), price) {
            ("running", Some(p)) => format!("~${:.3}/h", p + PUBLIC_IPV4_HOUR),
            ("running", None) => "price unknown (the price could not be read)".to_string(),
            _ => "-".to_string(),
        };
        let kind = kind(b);
        println!(
            "  {} {:<13} {:<14} {:<9} {:<21} purpose={} age={} expires={} runs={} {}",
            b.id,
            b.state,
            b.itype,
            if b.spot { "spot" } else { "on-demand" },
            kind,
            b.purpose,
            clock::age(now.saturating_sub(b.launched_at)),
            b.expires_at.map(clock::format_utc).unwrap_or_else(|| "?".into()),
            runs,
            cost
        );
    }

    let volumes = volumes(ctx)?;
    let mut monthly = 0.0;
    println!("volumes: {}", volumes.len());
    for v in &volumes {
        let size = v.get("Size").and_then(Value::as_f64).unwrap_or(0.0);
        let state = str_at(v, "/State").unwrap_or("?");
        // Only an unattached volume is storage that outlives its instance; an attached one
        // costs while its instance lives (a root volume, or the scratch volume of `remote run
        // --scratch-volume`) and goes with it when it is deleted on termination, which every
        // launch sets; a deleting one is already going.
        let cost = match state {
            "available" => {
                monthly += size * GP3_GB_MONTH;
                format!("~${:.2}/month", size * GP3_GB_MONTH)
            }
            "in-use" => {
                hourly += size * GP3_GB_MONTH / HOURS_PER_MONTH;
                format!("~${:.4}/h", size * GP3_GB_MONTH / HOURS_PER_MONTH)
            }
            _ => "-".to_string(),
        };
        let with_instance = match v.pointer("/Attachments/0/DeleteOnTermination") {
            Some(Value::Bool(true)) => " (deleted with it)",
            Some(Value::Bool(false)) => " (outlives it)",
            _ => "",
        };
        println!(
            "  {} {:<9} {:>4} GiB attached={}{with_instance} {cost}",
            str_at(v, "/VolumeId").unwrap_or("?"),
            state,
            size,
            str_at(v, "/Attachments/0/InstanceId").unwrap_or("-"),
        );
    }

    let requests = spot_requests(ctx)?;
    println!("spot requests: {}", requests.len());
    for r in &requests {
        println!(
            "  {} {:<9} instance={}",
            str_at(r, "/SpotInstanceRequestId").unwrap_or("?"),
            str_at(r, "/State").unwrap_or("?"),
            str_at(r, "/InstanceId").unwrap_or("-")
        );
    }

    let images = ami::list_images(ctx)?;
    let (current, _) = ami::split_current(&images);
    println!("images: {}", images.len());
    for image in &images {
        let mark = if current.contains(image) { "current" } else { "old" };
        println!(
            "  {} {:<12} {:<9} {:<7} created={} {}",
            image.id,
            image.os.map_or_else(|| "?".to_string(), |os| image.kind.label(os)),
            image.state,
            mark,
            clock::format_utc(image.created_at),
            image.name
        );
    }
    let snapshots = snapshots(ctx)?;
    println!("snapshots: {}", snapshots.len());
    for s in &snapshots {
        let full = s.get("FullSnapshotSizeInBytes").and_then(Value::as_f64).map(|b| b / GIB);
        let size = full.or_else(|| s.get("VolumeSize").and_then(Value::as_f64)).unwrap_or(0.0);
        monthly += size * SNAPSHOT_GB_MONTH;
        println!(
            "  {} {:<9} {:.1} GiB{} ~${:.2}/month",
            str_at(s, "/SnapshotId").unwrap_or("?"),
            str_at(s, "/State").unwrap_or("?"),
            size,
            if full.is_some() { "" } else { " (volume size, upper bound)" },
            size * SNAPSHOT_GB_MONTH
        );
    }

    match bucket_usage(ctx)? {
        Some((bytes, count)) => {
            monthly += bytes / GIB * S3_GB_MONTH;
            println!(
                "bucket {}: {:.2} GiB in {count} objects ~${:.2}/month",
                ctx.bucket(),
                bytes / GIB,
                bytes / GIB * S3_GB_MONTH
            );
        }
        None => println!("bucket {}: does not exist", ctx.bucket()),
    }
    let groups =
        ctx.aws.json(["logs", "describe-log-groups", "--log-group-name-prefix", LOG_GROUP])?;
    if let Some(group) = array_at(&groups, "/logGroups")
        .iter()
        .find(|g| str_at(g, "/logGroupName") == Some(LOG_GROUP))
    {
        let bytes = group.get("storedBytes").and_then(Value::as_f64).unwrap_or(0.0);
        monthly += bytes / GIB * LOGS_GB_MONTH;
        println!("log group {LOG_GROUP}: {:.1} MiB stored", bytes / 1024.0 / 1024.0);
    }

    infrastructure(ctx)?;
    let counts = counts(ctx)?;
    println!(
        "estimated: ~${hourly:.3}/h for running instances and their volumes, ~${monthly:.2}/month \
         for storage"
    );
    println!(
        "summary: running instances: {}, unattached volumes: {}, open spot requests: {}",
        counts.instances, counts.unattached_volumes, counts.open_spot_requests
    );
    Ok(())
}

/// Prints the free resources `setup` maintains: the default VPC, the security group, the IAM
/// role with its policies, the instance profile, and the agent policy. `missing` means
/// `remote setup` has not run (or something removed the resource).
fn infrastructure(ctx: &Ctx) -> anyhow::Result<()> {
    let found = |result: Result<Value, AwsError>| -> anyhow::Result<Option<Value>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    };
    println!("infrastructure (no running cost):");
    let vpc = setup::find_default_vpc(ctx)?;
    println!("  default VPC: {}", vpc.as_deref().unwrap_or("missing"));
    let group = match &vpc {
        Some(vpc) => setup::find_security_group(ctx, vpc)?,
        None => None,
    };
    match group {
        Some(group) => println!(
            "  security group {SECURITY_GROUP}: {}, {} inbound rule(s)",
            str_at(&group, "/GroupId").unwrap_or("?"),
            array_at(&group, "/IpPermissions").len()
        ),
        None => println!("  security group {SECURITY_GROUP}: missing"),
    }
    let role = ctx.role_name();
    if found(ctx.aws.json(["iam", "get-role", "--role-name", &role]))?.is_some() {
        let attached =
            ctx.aws.json(["iam", "list-attached-role-policies", "--role-name", &role])?;
        let inline = ctx.aws.json(["iam", "list-role-policies", "--role-name", &role])?;
        let mut names: Vec<String> = array_at(&attached, "/AttachedPolicies")
            .iter()
            .filter_map(|p| str_at(p, "/PolicyName").map(str::to_string))
            .collect();
        names.extend(
            array_at(&inline, "/PolicyNames")
                .iter()
                .filter_map(|p| p.as_str().map(|n| format!("{n} (inline)"))),
        );
        println!("  IAM role {role}: policies {}", names.join(", "));
    } else {
        println!("  IAM role {role}: missing");
    }
    let profile = ctx.aws.json(["iam", "get-instance-profile", "--instance-profile-name", &role]);
    let profile = if found(profile)?.is_some() { "present" } else { "missing" };
    println!("  instance profile {role}: {profile}");
    let policy = ctx.agent_policy_arn();
    let policy_found = found(ctx.aws.json(["iam", "get-policy", "--policy-arn", &policy]))?;
    let policy_name = policy.rsplit('/').next().unwrap_or(&policy);
    let policy_state = if policy_found.is_some() { "present" } else { "missing" };
    println!("  IAM policy {policy_name}: {policy_state}");
    Ok(())
}

/// What is known about the runs holding a builder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Holders {
    /// The runs with an unexpired lease (none: idle).
    Known(Vec<String>),
    /// The leases could not be read (the error); the builder counts as busy.
    Unknown(String),
    /// Not read: the kill switch terminates every builder and needs nothing from S3.
    Skipped,
}

impl Holders {
    /// Reads the leases of `instance`; a failed read is `Unknown`, except an expired SSO
    /// session, which stops everything.
    fn read(store: &S3Store<'_>, instance: &str, now: u64) -> anyhow::Result<Holders> {
        match lease::holders(store, instance, now) {
            Ok(runs) => Ok(Holders::Known(runs)),
            Err(error) if is_expired(&error) => Err(error),
            Err(error) => Ok(Holders::Unknown(format!("{error:#}"))),
        }
    }

    fn describe(&self) -> String {
        match self {
            Holders::Known(runs) if runs.is_empty() => "idle".to_string(),
            Holders::Known(runs) => runs.join(","),
            Holders::Unknown(_) => "unknown".to_string(),
            Holders::Skipped => "not read".to_string(),
        }
    }
}

/// Which builders `sweep` terminates: all with `--all`, else those known to hold no lease that
/// are older than the setup grace period (a builder whose leases cannot be read is kept).
pub fn doomed(builders: &[(Builder, Holders)], all: bool, now: u64) -> Vec<String> {
    builders
        .iter()
        .filter(|(b, holders)| {
            let idle = matches!(holders, Holders::Known(runs) if runs.is_empty());
            all || (idle && now.saturating_sub(b.launched_at) >= IDLE_GRACE_SECS)
        })
        .map(|(b, _)| b.id.clone())
        .collect()
}

/// Runs `cargo xtask remote sweep`. With `--all` (the kill switch) it reads nothing from S3:
/// every builder is terminated whatever its leases say.
pub fn sweep(ctx: &Ctx, args: SweepArgs) -> anyhow::Result<()> {
    let now = clock::now();
    let store = S3Store::new(&ctx.aws, ctx.bucket());
    let would = if args.dry_run { "would " } else { "" };

    let mut builders = Vec::new();
    for b in builder::list(ctx, "pending,running,stopping,stopped")? {
        let holders = if args.all { Holders::Skipped } else { Holders::read(&store, &b.id, now)? };
        builders.push((b, holders));
    }
    let doomed = doomed(&builders, args.all, now);
    for (b, holders) in &builders {
        let runs = holders.describe();
        if doomed.contains(&b.id) {
            println!("{would}terminate {} ({}, {}, runs: {runs})", b.id, b.itype, b.purpose);
        } else {
            println!("keep {} ({}, runs: {runs}, or launched under 5 min ago)", b.id, b.itype);
        }
    }
    if !args.dry_run {
        builder::terminate(ctx, &doomed)?;
    }

    cancel_open_spot_requests(ctx, args.dry_run)?;
    delete_unattached_volumes(ctx, args.dry_run)?;
    ami::prune(ctx, None, args.dry_run)?;
    delete_orphan_snapshots(ctx, now, args.dry_run)?;
    if args.dry_run {
        return Ok(());
    }

    // Terminated instances take a minute or two to disappear; spot requests close with them.
    let deadline = Instant::now() + Duration::from_secs(6 * 60);
    let counts = loop {
        let counts = counts(ctx)?;
        let instances_done = !args.all || counts.instances == 0;
        if (instances_done && counts.unattached_volumes == 0 && counts.open_spot_requests == 0)
            || Instant::now() > deadline
        {
            break counts;
        }
        std::thread::sleep(Duration::from_secs(15));
        cancel_open_spot_requests(ctx, false)?;
        delete_unattached_volumes(ctx, false)?;
    };
    println!("verify: running instances: {}", counts.instances);
    println!("verify: unattached volumes: {}", counts.unattached_volumes);
    println!("verify: open spot requests: {}", counts.open_spot_requests);
    let clean = counts.unattached_volumes == 0
        && counts.open_spot_requests == 0
        && (!args.all || counts.instances == 0);
    if !clean {
        bail!("sweep: something billable is left; see the counts above and `remote status`");
    }
    Ok(())
}

fn cancel_open_spot_requests(ctx: &Ctx, dry_run: bool) -> anyhow::Result<()> {
    let open: Vec<String> = spot_requests(ctx)?
        .iter()
        .filter(|r| str_at(r, "/State") == Some("open") && tags::is_project(r))
        .filter_map(|r| str_at(r, "/SpotInstanceRequestId").map(str::to_string))
        .collect();
    if open.is_empty() {
        return Ok(());
    }
    println!("{}cancel spot requests {open:?}", if dry_run { "would " } else { "" });
    if !dry_run {
        let mut args = vec!["ec2", "cancel-spot-instance-requests", "--spot-instance-request-ids"];
        args.extend(open.iter().map(String::as_str));
        ctx.aws.json(args)?;
    }
    Ok(())
}

fn delete_unattached_volumes(ctx: &Ctx, dry_run: bool) -> anyhow::Result<()> {
    for v in volumes(ctx)? {
        if str_at(&v, "/State") != Some("available") || !tags::is_project(&v) {
            continue;
        }
        let Some(id) = str_at(&v, "/VolumeId") else { continue };
        println!("{}delete unattached volume {id}", if dry_run { "would " } else { "" });
        if dry_run {
            continue;
        }
        match ctx.aws.json(["ec2", "delete-volume", "--volume-id", id]) {
            Ok(_) => {}
            Err(error) if error.kind == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Deletes project snapshots that no project image references, once they are complete and two
/// hours old (an image being created may not list its snapshot yet).
fn delete_orphan_snapshots(ctx: &Ctx, now: u64, dry_run: bool) -> anyhow::Result<()> {
    let referenced: BTreeSet<String> =
        ami::list_images(ctx)?.into_iter().flat_map(|i| i.snapshots).collect();
    for s in snapshots(ctx)? {
        let Some(id) = str_at(&s, "/SnapshotId") else { continue };
        let started = str_at(&s, "/StartTime").and_then(clock::parse_utc).unwrap_or(now);
        let orphan = !referenced.contains(id)
            && str_at(&s, "/State") == Some("completed")
            && now.saturating_sub(started) > 2 * 3600;
        if !orphan {
            continue;
        }
        println!("{}delete orphan snapshot {id}", if dry_run { "would " } else { "" });
        if !dry_run {
            ami::delete_snapshot(ctx, id)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::Os;

    fn b(id: &str, launched: u64) -> Builder {
        Builder {
            id: id.into(),
            state: "running".into(),
            itype: "c7g.4xlarge".into(),
            zone: "z".into(),
            spot: true,
            os: Some(Os::LinuxArm64),
            purpose: "builder".into(),
            launched_at: launched,
            expires_at: None,
            memory_gib: 32,
            image: "ami-1".into(),
            reusable: false,
            desktop: false,
            hardware: Hardware::Standard,
        }
    }

    #[test]
    fn the_kind_shows_a_desktop_and_any_hardware_beyond_the_standard() {
        let mut gpu = b("g", 0);
        gpu.os = Some(Os::Windows);
        gpu.desktop = true;
        gpu.hardware = Hardware::Gpu;
        assert_eq!(kind(&gpu), "windows+desktop+gpu");
        let mut wsl = b("w", 0);
        wsl.os = Some(Os::Windows);
        wsl.hardware = Hardware::Nested;
        assert_eq!(kind(&wsl), "windows+nested");
        assert_eq!(kind(&b("l", 0)), "linux-arm64");
    }

    #[test]
    fn the_on_demand_price_of_a_builder_is_read_from_the_price_list() {
        let filters = on_demand_filters("eu-north-1", Os::Windows, "g4dn.2xlarge");
        assert!(filters.contains(&"Type=TERM_MATCH,Field=instanceType,Value=g4dn.2xlarge".into()));
        assert!(filters.contains(&"Type=TERM_MATCH,Field=regionCode,Value=eu-north-1".into()));
        assert!(filters.contains(&"Type=TERM_MATCH,Field=operatingSystem,Value=Windows".into()));
        assert!(filters.contains(&"Type=TERM_MATCH,Field=tenancy,Value=Shared".into()));
        assert!(
            on_demand_filters("r", Os::LinuxX64, "c7i.4xlarge")
                .contains(&"Type=TERM_MATCH,Field=operatingSystem,Value=Linux".into())
        );
        // The shape `pricing get-products` returns (eu-north-1, 2026-11-21): each product a JSON
        // document in a string.
        let product = serde_json::json!({
            "product": {"attributes": {"instanceType": "g4dn.2xlarge"}},
            "terms": {"OnDemand": {"X.JRTCKXETXF": {"priceDimensions": {
                "X.JRTCKXETXF.6YS6EN2CT7": {"unit": "Hrs", "pricePerUnit": {"USD": "1.1660000000"}}
            }}}}
        });
        let answer = serde_json::json!({"PriceList": [product.to_string()]});
        assert_eq!(parse_on_demand(&answer), Some(1.166));
        assert_eq!(parse_on_demand(&serde_json::json!({"PriceList": []})), None);
        assert_eq!(parse_on_demand(&serde_json::json!({"PriceList": ["not json"]})), None);
    }

    #[test]
    fn sweep_spares_busy_unknown_and_just_launched_builders_unless_all() {
        let now = 10_000;
        let builders = vec![
            (b("idle", now - 600), Holders::Known(vec![])),
            (b("busy", now - 600), Holders::Known(vec!["run-1".to_string()])),
            (b("booting", now - 60), Holders::Known(vec![])),
            (b("unreadable", now - 600), Holders::Unknown("S3 unreachable".into())),
        ];
        assert_eq!(doomed(&builders, false, now), ["idle"]);
        assert_eq!(doomed(&builders, true, now), ["idle", "busy", "booting", "unreadable"]);
    }

    #[test]
    fn the_kill_switch_needs_no_lease_information() {
        let now = 10_000;
        let builders = vec![(b("a", now), Holders::Skipped), (b("b", now - 600), Holders::Skipped)];
        assert_eq!(doomed(&builders, true, now), ["a", "b"]);
        assert!(doomed(&builders, false, now).is_empty(), "skipped never counts as idle");
        assert_eq!(Holders::Unknown("x".into()).describe(), "unknown");
        assert_eq!(Holders::Known(vec![]).describe(), "idle");
    }
}
