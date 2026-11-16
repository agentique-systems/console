//! Instance choice: the lowest current spot price per vCPU among candidate types that meet the
//! memory floor (Linux: 2 GiB per parallel job, one job per vCPU; Windows: 16 GiB, 32 GiB with
//! `--gpui`).
//!
//! Candidates are families, not a fixed type: prices come from `describe-spot-price-history`
//! and sizes from `describe-instance-types` at the moment of the choice. Whatever the table
//! says, a type is never chosen when it is bare metal, has a GPU, has more than
//! [`MAX_VCPUS`] vCPUs, is a Mac host, or has the wrong architecture.

use std::collections::BTreeMap;

use anyhow::Context as _;
use serde_json::Value;

use super::{Ctx, Os, aws, clock, setup};

/// The largest builder this tool launches.
pub const MAX_VCPUS: u32 = 64;

/// Candidate instance types per OS: one size per family (16 vCPU for Linux, 8 or 4 vCPU for
/// Windows, whose licence is billed per vCPU).
pub fn candidates(os: Os) -> &'static [&'static str] {
    match os {
        Os::LinuxArm64 => &[
            "c6g.4xlarge",
            "c7g.4xlarge",
            "c8g.4xlarge",
            "m6g.4xlarge",
            "m7g.4xlarge",
            "m8g.4xlarge",
        ],
        Os::LinuxX64 => &[
            "c6a.4xlarge",
            "c7a.4xlarge",
            "c6i.4xlarge",
            "c7i.4xlarge",
            "m6a.4xlarge",
            "m7a.4xlarge",
            "m6i.4xlarge",
            "m7i.4xlarge",
        ],
        Os::Windows => &[
            "c6a.2xlarge",
            "c7a.2xlarge",
            "c6i.2xlarge",
            "c7i.2xlarge",
            "m6a.2xlarge",
            "m7a.2xlarge",
            "m6i.2xlarge",
            "m7i.2xlarge",
            "r6i.xlarge",
            "r7i.xlarge",
        ],
    }
}

/// The memory floor in GiB for a builder with `vcpus` vCPUs.
pub fn memory_floor_gib(os: Os, gpui: bool, vcpus: u32) -> u64 {
    match os {
        Os::Windows if gpui => 32,
        Os::Windows => 16,
        Os::LinuxArm64 | Os::LinuxX64 => 2 * u64::from(vcpus),
    }
}

/// What `describe-instance-types` says about one type.
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    /// Instance type name.
    pub name: String,
    /// Default vCPU count.
    pub vcpus: u32,
    /// Memory in MiB.
    pub memory_mib: u64,
    /// Supported architectures (`arm64`, `x86_64`, ...).
    pub architectures: Vec<String>,
    /// Bare-metal type.
    pub bare_metal: bool,
    /// Has a GPU or other accelerator.
    pub accelerated: bool,
}

/// The current spot price of one type in one availability zone.
#[derive(Clone, Debug, PartialEq)]
pub struct Quote {
    /// Instance type name.
    pub itype: String,
    /// Availability zone.
    pub zone: String,
    /// USD per hour.
    pub price: f64,
}

/// A launchable choice.
#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    /// Instance type name.
    pub itype: String,
    /// Availability zone.
    pub zone: String,
    /// Spot price, USD per hour.
    pub price: f64,
    /// vCPUs.
    pub vcpus: u32,
    /// Memory in GiB.
    pub memory_gib: u64,
}

impl Offer {
    /// USD per vCPU-hour.
    pub fn per_vcpu(&self) -> f64 {
        self.price / f64::from(self.vcpus.max(1))
    }
}

/// One row of the candidate table.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// The offer.
    pub offer: Offer,
    /// `None` when eligible, else why not.
    pub rejected: Option<String>,
}

/// Why a type may never be launched, whatever its price.
pub fn forbidden(os: Os, spec: &Spec) -> Option<String> {
    if spec.bare_metal || spec.name.ends_with(".metal") {
        return Some("bare metal".into());
    }
    if spec.accelerated {
        return Some("GPU or accelerator".into());
    }
    if spec.name.starts_with("mac") {
        return Some("Mac host".into());
    }
    if spec.vcpus > MAX_VCPUS {
        return Some(format!("{} vCPU > {MAX_VCPUS}", spec.vcpus));
    }
    if !spec.architectures.iter().any(|a| a == os.ec2_arch()) {
        return Some(format!("not {}", os.ec2_arch()));
    }
    None
}

/// Builds the candidate table: every quote becomes a row; rows that may be launched come
/// first, cheapest per vCPU first (ties: cheaper per hour, then name and zone).
pub fn rank(os: Os, gpui: bool, specs: &[Spec], quotes: &[Quote], zones: &[String]) -> Vec<Row> {
    let mut rows: Vec<Row> = quotes
        .iter()
        .map(|quote| {
            let spec = specs.iter().find(|s| s.name == quote.itype);
            let (vcpus, memory_gib) = spec.map_or((0, 0), |s| (s.vcpus, s.memory_mib / 1024));
            let offer = Offer {
                itype: quote.itype.clone(),
                zone: quote.zone.clone(),
                price: quote.price,
                vcpus,
                memory_gib,
            };
            let rejected = match spec {
                None => Some("unknown type".to_string()),
                Some(spec) => forbidden(os, spec).or_else(|| {
                    let floor = memory_floor_gib(os, gpui, spec.vcpus);
                    if spec.memory_mib < floor * 1024 {
                        Some(format!("{} GiB < {floor} GiB floor", spec.memory_mib / 1024))
                    } else if !zones.contains(&quote.zone) {
                        Some("no subnet in zone".to_string())
                    } else {
                        None
                    }
                }),
            };
            Row { offer, rejected }
        })
        .collect();
    rows.sort_by(|a, b| {
        a.rejected
            .is_some()
            .cmp(&b.rejected.is_some())
            .then(a.offer.per_vcpu().total_cmp(&b.offer.per_vcpu()))
            .then(a.offer.price.total_cmp(&b.offer.price))
            .then(a.offer.itype.cmp(&b.offer.itype))
            .then(a.offer.zone.cmp(&b.offer.zone))
    });
    rows
}

/// Parses `describe-instance-types` output.
pub fn parse_specs(value: &Value) -> Vec<Spec> {
    aws::array_at(value, "/InstanceTypes")
        .iter()
        .filter_map(|t| {
            let name = aws::str_at(t, "/InstanceType")?.to_string();
            let vcpus = t.pointer("/VCpuInfo/DefaultVCpus")?.as_u64()?;
            let memory_mib = t.pointer("/MemoryInfo/SizeInMiB")?.as_u64()?;
            let architectures = aws::array_at(t, "/ProcessorInfo/SupportedArchitectures")
                .iter()
                .filter_map(|a| a.as_str().map(str::to_string))
                .collect();
            let accelerated = t.get("GpuInfo").is_some()
                || t.get("InferenceAcceleratorInfo").is_some()
                || t.get("FpgaInfo").is_some()
                || t.get("NeuronInfo").is_some();
            Some(Spec {
                name,
                vcpus: u32::try_from(vcpus).ok()?,
                memory_mib,
                architectures,
                bare_metal: t.get("BareMetal").and_then(Value::as_bool).unwrap_or(false),
                accelerated,
            })
        })
        .collect()
}

/// Parses `describe-spot-price-history` output, keeping the newest price per type and zone.
pub fn parse_quotes(value: &Value) -> Vec<Quote> {
    let mut newest: BTreeMap<(String, String), (u64, f64)> = BTreeMap::new();
    for entry in aws::array_at(value, "/SpotPriceHistory") {
        let (Some(itype), Some(zone), Some(price)) = (
            aws::str_at(entry, "/InstanceType"),
            aws::str_at(entry, "/AvailabilityZone"),
            aws::str_at(entry, "/SpotPrice").and_then(|p| p.parse::<f64>().ok()),
        ) else {
            continue;
        };
        let at = aws::str_at(entry, "/Timestamp").and_then(clock::parse_utc).unwrap_or(0);
        let slot = newest.entry((itype.to_string(), zone.to_string())).or_insert((at, price));
        if at >= slot.0 {
            *slot = (at, price);
        }
    }
    newest.into_iter().map(|((itype, zone), (_, price))| Quote { itype, zone, price }).collect()
}

/// Queries prices and sizes for `os` and ranks them for the given zones.
pub fn table(ctx: &Ctx, os: Os, gpui: bool, zones: &[String]) -> anyhow::Result<Vec<Row>> {
    let types = candidates(os);
    let specs = ctx.aws.json([
        "ec2",
        "describe-instance-types",
        "--filters",
        &format!("Name=instance-type,Values={}", types.join(",")),
    ])?;
    let start = clock::format_utc(clock::now());
    let mut args = vec![
        "ec2",
        "describe-spot-price-history",
        "--start-time",
        &start,
        "--product-descriptions",
        os.product_description(),
        "--instance-types",
    ];
    args.extend_from_slice(types);
    let quotes = ctx.aws.json(args)?;
    Ok(rank(os, gpui, &parse_specs(&specs), &parse_quotes(&quotes), zones))
}

/// The eligible offers, best first.
pub fn eligible(rows: &[Row]) -> Vec<Offer> {
    rows.iter().filter(|r| r.rejected.is_none()).map(|r| r.offer.clone()).collect()
}

/// Arguments for `cargo xtask remote prices`.
#[derive(clap::Args, Debug)]
pub struct Args {
    /// Only this OS (default: every OS).
    #[arg(long, value_enum)]
    os: Option<Os>,
    /// Apply the Windows GPUI memory floor (32 GiB).
    #[arg(long)]
    gpui: bool,
}

/// Runs `cargo xtask remote prices`.
pub fn run(ctx: &Ctx, args: Args) -> anyhow::Result<()> {
    let zones = setup::default_zones(ctx)?;
    let oses = args.os.map_or_else(|| Os::ALL.to_vec(), |os| vec![os]);
    for os in oses {
        let rows = table(ctx, os, args.gpui, &zones).with_context(|| os.name())?;
        println!("{} (spot, {}):", os.name(), os.product_description());
        println!(
            "  {:<14} {:<12} {:>4} {:>5} {:>9} {:>11}  verdict",
            "type", "zone", "vCPU", "GiB", "$/h", "$/vCPU-h"
        );
        for row in &rows {
            let o = &row.offer;
            println!(
                "  {:<14} {:<12} {:>4} {:>5} {:>9.4} {:>11.5}  {}",
                o.itype,
                o.zone,
                o.vcpus,
                o.memory_gib,
                o.price,
                o.per_vcpu(),
                row.rejected.as_deref().unwrap_or("ok")
            );
        }
        match eligible(&rows).first() {
            Some(o) => println!(
                "  choice: {} in {} at ${:.4}/h (${:.5} per vCPU-hour)\n",
                o.itype,
                o.zone,
                o.price,
                o.per_vcpu()
            ),
            None => println!("  choice: none eligible\n"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, vcpus: u32, gib: u64, arch: &str) -> Spec {
        Spec {
            name: name.into(),
            vcpus,
            memory_mib: gib * 1024,
            architectures: vec![arch.into()],
            bare_metal: false,
            accelerated: false,
        }
    }

    fn quote(itype: &str, zone: &str, price: f64) -> Quote {
        Quote { itype: itype.into(), zone: zone.into(), price }
    }

    fn zones() -> Vec<String> {
        vec!["z-a".into(), "z-b".into()]
    }

    #[test]
    fn the_cheapest_price_per_vcpu_that_meets_the_floor_wins() {
        let specs = [
            spec("c7g.4xlarge", 16, 32, "arm64"),
            spec("m7g.4xlarge", 16, 64, "arm64"),
            spec("c7g.2xlarge", 8, 16, "arm64"),
        ];
        let quotes = [
            quote("m7g.4xlarge", "z-a", 0.0797),
            quote("c7g.4xlarge", "z-b", 0.0712),
            quote("c7g.4xlarge", "z-a", 0.0685),
            quote("c7g.2xlarge", "z-a", 0.0300),
        ];
        let rows = rank(Os::LinuxArm64, false, &specs, &quotes, &zones());
        let best = &eligible(&rows)[0];
        assert_eq!((best.itype.as_str(), best.zone.as_str()), ("c7g.2xlarge", "z-a"));
        assert_eq!(eligible(&rows).len(), 4);
        assert_eq!(eligible(&rows)[1].itype, "c7g.4xlarge");
        assert_eq!(eligible(&rows)[1].zone, "z-a");
    }

    #[test]
    fn linux_needs_two_gib_per_vcpu() {
        let specs = [spec("c7g.4xlarge", 16, 30, "arm64"), spec("m7g.4xlarge", 16, 64, "arm64")];
        let quotes = [quote("c7g.4xlarge", "z-a", 0.01), quote("m7g.4xlarge", "z-a", 0.09)];
        let rows = rank(Os::LinuxArm64, false, &specs, &quotes, &zones());
        assert_eq!(eligible(&rows)[0].itype, "m7g.4xlarge");
        let rejected = rows.iter().find(|r| r.offer.itype == "c7g.4xlarge").unwrap();
        assert_eq!(rejected.rejected.as_deref(), Some("30 GiB < 32 GiB floor"));
    }

    #[test]
    fn windows_floor_is_16_gib_or_32_with_gpui() {
        let specs = [spec("c6i.2xlarge", 8, 16, "x86_64"), spec("m6i.2xlarge", 8, 32, "x86_64")];
        let quotes = [quote("c6i.2xlarge", "z-a", 0.4044), quote("m6i.2xlarge", "z-a", 0.409)];
        let plain = rank(Os::Windows, false, &specs, &quotes, &zones());
        assert_eq!(eligible(&plain)[0].itype, "c6i.2xlarge");
        let gpui = rank(Os::Windows, true, &specs, &quotes, &zones());
        assert_eq!(eligible(&gpui).len(), 1);
        assert_eq!(eligible(&gpui)[0].itype, "m6i.2xlarge");
    }

    #[test]
    fn forbidden_types_are_never_eligible_however_cheap() {
        let mut metal = spec("c7g.metal", 64, 128, "arm64");
        metal.bare_metal = true;
        let mut gpu = spec("g5g.4xlarge", 16, 32, "arm64");
        gpu.accelerated = true;
        let specs = [
            metal,
            gpu,
            spec("c7g.24xlarge", 96, 192, "arm64"),
            spec("c7i.4xlarge", 16, 32, "x86_64"),
            spec("mac2.metal", 12, 16, "arm64"),
            spec("c7g.4xlarge", 16, 32, "arm64"),
        ];
        let quotes: Vec<Quote> = specs.iter().map(|s| quote(&s.name, "z-a", 0.001)).collect();
        let mut quotes = quotes;
        quotes.retain(|q| q.itype != "c7g.4xlarge");
        quotes.push(quote("c7g.4xlarge", "z-a", 10.0));
        let rows = rank(Os::LinuxArm64, false, &specs, &quotes, &zones());
        let ok = eligible(&rows);
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].itype, "c7g.4xlarge");
        let reasons: Vec<_> = rows.iter().filter_map(|r| r.rejected.clone()).collect();
        assert!(reasons.contains(&"bare metal".to_string()));
        assert!(reasons.contains(&"GPU or accelerator".to_string()));
        assert!(reasons.contains(&"96 vCPU > 64".to_string()));
        assert!(reasons.contains(&"not arm64".to_string()));
    }

    #[test]
    fn zones_without_a_subnet_and_unknown_types_are_rejected() {
        let specs = [spec("c7g.4xlarge", 16, 32, "arm64")];
        let quotes = [quote("c7g.4xlarge", "z-c", 0.01), quote("x9.huge", "z-a", 0.01)];
        let rows = rank(Os::LinuxArm64, false, &specs, &quotes, &zones());
        assert!(eligible(&rows).is_empty());
    }

    #[test]
    fn aws_output_is_parsed_and_the_newest_price_wins() {
        let types = serde_json::json!({"InstanceTypes": [{
            "InstanceType": "c7g.4xlarge", "BareMetal": false,
            "VCpuInfo": {"DefaultVCpus": 16}, "MemoryInfo": {"SizeInMiB": 32768},
            "ProcessorInfo": {"SupportedArchitectures": ["arm64"]}
        }, {
            "InstanceType": "g5g.4xlarge", "BareMetal": false,
            "VCpuInfo": {"DefaultVCpus": 16}, "MemoryInfo": {"SizeInMiB": 32768},
            "ProcessorInfo": {"SupportedArchitectures": ["arm64"]},
            "GpuInfo": {"Gpus": []}
        }]});
        let specs = parse_specs(&types);
        assert_eq!(specs[0], spec("c7g.4xlarge", 16, 32, "arm64"));
        assert!(specs[1].accelerated);

        let history = serde_json::json!({"SpotPriceHistory": [
            {"InstanceType": "c7g.4xlarge", "AvailabilityZone": "z-a", "SpotPrice": "0.070000",
             "Timestamp": "2026-11-15T10:00:00+00:00"},
            {"InstanceType": "c7g.4xlarge", "AvailabilityZone": "z-a", "SpotPrice": "0.068500",
             "Timestamp": "2026-11-15T12:00:00+00:00"},
            {"InstanceType": "c7g.4xlarge", "AvailabilityZone": "z-b", "SpotPrice": "0.071200",
             "Timestamp": "2026-11-15T11:00:00+00:00"}
        ]});
        let quotes = parse_quotes(&history);
        assert_eq!(
            quotes,
            vec![quote("c7g.4xlarge", "z-a", 0.0685), quote("c7g.4xlarge", "z-b", 0.0712)]
        );
    }

    #[test]
    fn every_candidate_is_within_the_limits() {
        for os in Os::ALL {
            for name in candidates(os) {
                assert!(!name.contains("metal") && !name.starts_with("mac"), "{name}");
                assert!(!name.starts_with('g') && !name.starts_with('p'), "{name}");
            }
        }
    }
}
