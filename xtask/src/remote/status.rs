//! `remote status` (every live resource tagged `Project=console`, with age and estimated cost)
//! and `remote sweep` (remove what is billable and not needed, then verify).
//!
//! Costs are estimates: running instances at their current spot price (on-demand prices are
//! not queried) plus the public IPv4 address; storage at the approximate list prices below.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use anyhow::bail;
use serde_json::Value;

use super::aws::{ErrorKind, array_at, str_at};
use super::builder::{self, Builder};
use super::lease::{self, S3Store};
use super::{Ctx, LOG_GROUP, ami, clock, tags};

/// Approximate list prices, USD (us-east-1; other regions differ by a few percent).
const GP3_GB_MONTH: f64 = 0.08;
const SNAPSHOT_GB_MONTH: f64 = 0.05;
const S3_GB_MONTH: f64 = 0.023;
const LOGS_GB_MONTH: f64 = 0.03;
const PUBLIC_IPV4_HOUR: f64 = 0.005;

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
        let runs = lease::holders(&store, &b.id, now)?;
        let price = if b.spot && b.state == "running" { spot_price(ctx, b) } else { None };
        if b.state == "running" {
            hourly += price.unwrap_or(0.0) + PUBLIC_IPV4_HOUR;
        }
        let cost = match (b.state.as_str(), price) {
            ("running", Some(p)) => format!("~${:.3}/h", p + PUBLIC_IPV4_HOUR),
            ("running", None) => "on-demand price not queried".to_string(),
            _ => "-".to_string(),
        };
        println!(
            "  {} {:<13} {:<12} {:<9} {:<11} purpose={} age={} expires={} runs={} {}",
            b.id,
            b.state,
            b.itype,
            if b.spot { "spot" } else { "on-demand" },
            b.os.map_or("?", |os| os.name()),
            b.purpose,
            clock::age(now.saturating_sub(b.launched_at)),
            b.expires_at.map(clock::format_utc).unwrap_or_else(|| "?".into()),
            if runs.is_empty() { "idle".to_string() } else { runs.join(",") },
            cost
        );
    }

    let volumes = volumes(ctx)?;
    let mut monthly = 0.0;
    println!("volumes: {}", volumes.len());
    for v in &volumes {
        let size = v.get("Size").and_then(Value::as_f64).unwrap_or(0.0);
        let state = str_at(v, "/State").unwrap_or("?");
        // Only an unattached volume is storage that outlives its instance; an attached one is
        // deleted with it, and a deleting one is already going.
        let cost = if state == "available" {
            monthly += size * GP3_GB_MONTH;
            format!("~${:.2}/month", size * GP3_GB_MONTH)
        } else {
            "-".to_string()
        };
        println!(
            "  {} {:<9} {:>4} GiB attached={} {cost}",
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
            image.os.map_or("?", |os| os.name()),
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

    let counts = counts(ctx)?;
    println!("estimated: ~${hourly:.3}/h for running instances, ~${monthly:.2}/month for storage");
    println!(
        "summary: running instances: {}, unattached volumes: {}, open spot requests: {}",
        counts.instances, counts.unattached_volumes, counts.open_spot_requests
    );
    Ok(())
}

/// Which builders `sweep` terminates: all with `--all`, else those without a live lease that
/// are older than the setup grace period.
pub fn doomed(builders: &[(Builder, Vec<String>)], all: bool, now: u64) -> Vec<String> {
    builders
        .iter()
        .filter(|(b, runs)| {
            all || (runs.is_empty() && now.saturating_sub(b.launched_at) >= IDLE_GRACE_SECS)
        })
        .map(|(b, _)| b.id.clone())
        .collect()
}

/// Runs `cargo xtask remote sweep`.
pub fn sweep(ctx: &Ctx, args: SweepArgs) -> anyhow::Result<()> {
    let now = clock::now();
    let store = S3Store::new(&ctx.aws, ctx.bucket());
    let would = if args.dry_run { "would " } else { "" };

    let mut builders = Vec::new();
    for b in builder::list(ctx, "pending,running,stopping,stopped")? {
        let runs = lease::holders(&store, &b.id, now)?;
        builders.push((b, runs));
    }
    let doomed = doomed(&builders, args.all, now);
    for (b, runs) in &builders {
        if doomed.contains(&b.id) {
            println!("{would}terminate {} ({}, {}, runs: {runs:?})", b.id, b.itype, b.purpose);
        } else {
            println!("keep {} ({}, busy with {runs:?} or launched under 5 min ago)", b.id, b.itype);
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
        }
    }

    #[test]
    fn sweep_spares_busy_and_just_launched_builders_unless_all() {
        let now = 10_000;
        let builders = vec![
            (b("idle", now - 600), vec![]),
            (b("busy", now - 600), vec!["run-1".to_string()]),
            (b("booting", now - 60), vec![]),
        ];
        assert_eq!(doomed(&builders, false, now), ["idle"]);
        assert_eq!(doomed(&builders, true, now), ["idle", "busy", "booting"]);
    }
}
