//! `remote setup`: creates what is missing and corrects what differs, and changes nothing on a
//! second run. It prints one line per resource: `created`, `updated`, or `ok`.
//!
//! | Resource | Shape |
//! |---|---|
//! | default VPC | the region's default VPC and its public subnets (created if the region has none) |
//! | security group `console-builder` | in the default VPC, **no inbound rules** (any found are removed) |
//! | bucket `console-build-<account>-<region>` | public access blocked, default encryption, non-TLS access denied, lifecycle: `bundles/`, `results/`, `leases/` 3 days, `cache/` 14 days |
//! | log group `/console/remote` | 7-day retention |
//! | IAM role and instance profile `console-builder-<region>` | the policy `console-builder-ssm-<region>` (SSM agent: Run Command only, [`agent_policy`]), read `bundles/` and `cache/`, write `results/` and `cache/`, write to the log group |
//!
//! No NAT gateway, load balancer, Elastic IP, VPC endpoint, key pair, or inbound rule is ever
//! created. A resource with one of these names that does not carry `Project=console` is not
//! modified; setup stops instead.

use anyhow::{Context as _, bail};
use serde_json::{Value, json};

use super::aws::{ArgFile, ErrorKind, array_at, str_at};
use super::tags::{self, Tags};
use super::{Ctx, LOG_GROUP, SECURITY_GROUP, clock};

/// The AWS-managed SSM policy, which grants more than the builders need (parameters,
/// associations, inventory, Session Manager). `setup` detaches it where an older setup attached
/// it; [`agent_policy`] replaces it.
const MANAGED_SSM_POLICY: &str = "policy/AmazonSSMManagedInstanceCore";

/// The inline policy of the builder role.
const INLINE_POLICY: &str = "console-builder-access";

/// Lifecycle rules: (id, prefix, expiry in days).
const LIFECYCLE: &[(&str, &str, u64)] = &[
    ("expire-bundles", "bundles/", 3),
    ("expire-results", "results/", 3),
    ("expire-leases", "leases/", 3),
    ("expire-cache", "cache/", 14),
];

/// Log retention in days.
const LOG_RETENTION_DAYS: u64 = 7;

/// The network the builders launch into.
pub struct Infra {
    /// Default subnets: (availability zone, subnet ID).
    pub subnets: Vec<(String, String)>,
    /// The `console-builder` security group.
    pub security_group: String,
}

impl Infra {
    /// Finds the default VPC's subnets and the security group, and checks that the group has no
    /// inbound rules. Creates nothing.
    pub fn lookup(ctx: &Ctx) -> anyhow::Result<Infra> {
        let hint = "run `cargo xtask remote setup` first";
        let vpc = find_default_vpc(ctx)?.with_context(|| format!("no default VPC; {hint}"))?;
        let subnets = default_subnets(ctx, &vpc)?;
        if subnets.is_empty() {
            bail!("the default VPC {vpc} has no default subnets; {hint}");
        }
        let group = find_security_group(ctx, &vpc)?
            .with_context(|| format!("no security group {SECURITY_GROUP}; {hint}"))?;
        if !array_at(&group, "/IpPermissions").is_empty() {
            bail!("security group {SECURITY_GROUP} has inbound rules; {hint} (it removes them)");
        }
        let security_group = str_at(&group, "/GroupId").context("GroupId")?.to_string();
        Ok(Infra { subnets, security_group })
    }

    /// The availability zones with a default subnet.
    pub fn zones(&self) -> Vec<String> {
        self.subnets.iter().map(|(zone, _)| zone.clone()).collect()
    }

    /// The default subnet of `zone`.
    pub fn subnet(&self, zone: &str) -> Option<&str> {
        self.subnets.iter().find(|(z, _)| z == zone).map(|(_, s)| s.as_str())
    }
}

/// The zones that builders can launch in: those of the default subnets, or every zone of the
/// region before setup has run.
pub fn default_zones(ctx: &Ctx) -> anyhow::Result<Vec<String>> {
    if let Some(vpc) = find_default_vpc(ctx)? {
        let subnets = default_subnets(ctx, &vpc)?;
        if !subnets.is_empty() {
            return Ok(subnets.into_iter().map(|(zone, _)| zone).collect());
        }
    }
    let zones = ctx.aws.json(["ec2", "describe-availability-zones"])?;
    Ok(array_at(&zones, "/AvailabilityZones")
        .iter()
        .filter_map(|z| str_at(z, "/ZoneName").map(str::to_string))
        .collect())
}

pub(super) fn find_default_vpc(ctx: &Ctx) -> anyhow::Result<Option<String>> {
    let vpcs =
        ctx.aws.json(["ec2", "describe-vpcs", "--filters", "Name=is-default,Values=true"])?;
    Ok(str_at(&vpcs, "/Vpcs/0/VpcId").map(str::to_string))
}

fn default_subnets(ctx: &Ctx, vpc: &str) -> anyhow::Result<Vec<(String, String)>> {
    let subnets = ctx.aws.json([
        "ec2",
        "describe-subnets",
        "--filters",
        &format!("Name=vpc-id,Values={vpc}"),
        "Name=default-for-az,Values=true",
    ])?;
    let mut list: Vec<(String, String)> = array_at(&subnets, "/Subnets")
        .iter()
        .filter_map(|s| {
            Some((str_at(s, "/AvailabilityZone")?.to_string(), str_at(s, "/SubnetId")?.to_string()))
        })
        .collect();
    list.sort();
    Ok(list)
}

pub(super) fn find_security_group(ctx: &Ctx, vpc: &str) -> anyhow::Result<Option<Value>> {
    let groups = ctx.aws.json([
        "ec2",
        "describe-security-groups",
        "--filters",
        &format!("Name=vpc-id,Values={vpc}"),
        &format!("Name=group-name,Values={SECURITY_GROUP}"),
    ])?;
    let group = array_at(&groups, "/SecurityGroups").first().cloned();
    if let Some(group) = &group
        && !tags::is_project(group)
    {
        bail!("security group {SECURITY_GROUP} exists without Project=console; not touching it");
    }
    Ok(group)
}

/// Counts changes and prints one line per resource.
struct Report {
    changes: u32,
}

impl Report {
    fn ok(&mut self, what: &str) {
        println!("ok       {what}");
    }

    fn changed(&mut self, verb: &str, what: &str) {
        self.changes += 1;
        println!("{verb:<8} {what}");
    }
}

/// Runs `cargo xtask remote setup`.
pub fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let mut report = Report { changes: 0 };
    let infra_tags = Tags::new("builder", None);
    let vpc = ensure_default_vpc(ctx, &mut report, &infra_tags)?;
    ensure_security_group(ctx, &mut report, &infra_tags, &vpc)?;
    ensure_bucket(ctx, &mut report)?;
    ensure_log_group(ctx, &mut report, &infra_tags)?;
    ensure_role(ctx, &mut report, &infra_tags)?;
    if report.changes == 0 {
        println!("setup: nothing changed");
    } else {
        println!("setup: {} change(s)", report.changes);
    }
    Ok(())
}

fn ensure_default_vpc(ctx: &Ctx, report: &mut Report, tags: &Tags) -> anyhow::Result<String> {
    if let Some(vpc) = find_default_vpc(ctx)? {
        report.ok(&format!("default VPC {vpc}"));
        return Ok(vpc);
    }
    let created = ctx.aws.json(["ec2", "create-default-vpc"])?;
    let vpc = str_at(&created, "/Vpc/VpcId").context("create-default-vpc: no VpcId")?.to_string();
    let mut resources = vec![vpc.clone()];
    resources.extend(default_subnets(ctx, &vpc)?.into_iter().map(|(_, subnet)| subnet));
    let gateways = ctx.aws.json([
        "ec2",
        "describe-internet-gateways",
        "--filters",
        &format!("Name=attachment.vpc-id,Values={vpc}"),
    ])?;
    resources.extend(
        array_at(&gateways, "/InternetGateways")
            .iter()
            .filter_map(|g| str_at(g, "/InternetGatewayId").map(str::to_string)),
    );
    let request = ArgFile::new(&json!({"Resources": resources, "Tags": tags.list()}).to_string())?;
    ctx.aws.json(["ec2", "create-tags", "--cli-input-json", &request.uri()])?;
    report.changed("created", &format!("default VPC {vpc} ({} tagged resources)", resources.len()));
    Ok(vpc)
}

fn ensure_security_group(
    ctx: &Ctx,
    report: &mut Report,
    tags: &Tags,
    vpc: &str,
) -> anyhow::Result<()> {
    let what = format!("security group {SECURITY_GROUP} (no inbound rules)");
    let Some(group) = find_security_group(ctx, vpc)? else {
        let request = json!({
            "GroupName": SECURITY_GROUP,
            "Description": "Console build farm: no inbound rules",
            "VpcId": vpc,
            "TagSpecifications": tags.specifications(&["security-group"]),
        });
        let request = ArgFile::new(&request.to_string())?;
        ctx.aws.json(["ec2", "create-security-group", "--cli-input-json", &request.uri()])?;
        report.changed("created", &what);
        return Ok(());
    };
    let inbound = array_at(&group, "/IpPermissions");
    if inbound.is_empty() {
        report.ok(&what);
        return Ok(());
    }
    let id = str_at(&group, "/GroupId").context("GroupId")?;
    let request = ArgFile::new(&json!({"GroupId": id, "IpPermissions": inbound}).to_string())?;
    ctx.aws.json(["ec2", "revoke-security-group-ingress", "--cli-input-json", &request.uri()])?;
    report.changed("updated", &format!("{what}: removed {} inbound rule(s)", inbound.len()));
    Ok(())
}

/// The bucket policy: deny every request that does not use TLS.
pub fn bucket_policy(partition: &str, bucket: &str) -> Value {
    json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Sid": "DenyInsecureTransport",
            "Effect": "Deny",
            "Principal": "*",
            "Action": "s3:*",
            "Resource": [
                format!("arn:{partition}:s3:::{bucket}"),
                format!("arn:{partition}:s3:::{bucket}/*"),
            ],
            "Condition": {"Bool": {"aws:SecureTransport": "false"}},
        }],
    })
}

/// The lifecycle configuration: expire the transient prefixes, abort stale uploads.
pub fn lifecycle() -> Value {
    let mut rules: Vec<Value> = LIFECYCLE
        .iter()
        .map(|(id, prefix, days)| {
            json!({"ID": id, "Filter": {"Prefix": prefix}, "Status": "Enabled",
                   "Expiration": {"Days": days}})
        })
        .collect();
    rules.push(json!({"ID": "abort-incomplete-uploads", "Filter": {"Prefix": ""},
                      "Status": "Enabled",
                      "AbortIncompleteMultipartUpload": {"DaysAfterInitiation": 1}}));
    json!({"Rules": rules})
}

/// Lifecycle rules reduced to what this tool sets, for comparison with what S3 returns.
fn lifecycle_summary(rules: &[Value]) -> Vec<(String, String, String, u64, u64)> {
    let mut summary: Vec<_> = rules
        .iter()
        .map(|r| {
            let text = |p: &str| str_at(r, p).unwrap_or("").to_string();
            let number = |p: &str| r.pointer(p).and_then(Value::as_u64).unwrap_or(0);
            (
                text("/ID"),
                text("/Filter/Prefix"),
                text("/Status"),
                number("/Expiration/Days"),
                number("/AbortIncompleteMultipartUpload/DaysAfterInitiation"),
            )
        })
        .collect();
    summary.sort();
    summary
}

fn tag_pairs(list: &[Value]) -> Vec<(String, String)> {
    let mut pairs: Vec<_> = list
        .iter()
        .filter_map(|t| Some((str_at(t, "/Key")?.to_string(), str_at(t, "/Value")?.to_string())))
        .collect();
    pairs.sort();
    pairs
}

/// Reads a bucket setting; `None` when it is not set.
fn get_setting(ctx: &Ctx, op: &str, bucket: &str) -> anyhow::Result<Option<Value>> {
    match ctx.aws.json(["s3api", op, "--bucket", bucket]) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn ensure_bucket(ctx: &Ctx, report: &mut Report) -> anyhow::Result<()> {
    let bucket = ctx.bucket();
    match ctx.aws.json(["s3api", "head-bucket", "--bucket", &bucket]) {
        Ok(_) => report.ok(&format!("bucket {bucket}")),
        Err(error) if error.kind == ErrorKind::NotFound => {
            let mut args = vec!["s3api", "create-bucket", "--bucket", &bucket];
            let location = format!("LocationConstraint={}", ctx.region);
            if ctx.region != "us-east-1" {
                args.extend(["--create-bucket-configuration", &location]);
            }
            ctx.aws.json(args)?;
            report.changed("created", &format!("bucket {bucket}"));
        }
        Err(error) => return Err(error.into()),
    }

    let block = json!({"BlockPublicAcls": true, "IgnorePublicAcls": true,
                       "BlockPublicPolicy": true, "RestrictPublicBuckets": true});
    let current = get_setting(ctx, "get-public-access-block", &bucket)?;
    if current.as_ref().and_then(|v| v.get("PublicAccessBlockConfiguration")) == Some(&block) {
        report.ok("bucket: public access blocked");
    } else {
        ctx.aws.json([
            "s3api",
            "put-public-access-block",
            "--bucket",
            &bucket,
            "--public-access-block-configuration",
            &block.to_string(),
        ])?;
        report.changed("updated", "bucket: public access blocked");
    }

    let current = get_setting(ctx, "get-bucket-encryption", &bucket)?;
    let algorithm = current.as_ref().and_then(|v| {
        str_at(v, "/ServerSideEncryptionConfiguration/Rules/0/ApplyServerSideEncryptionByDefault/SSEAlgorithm")
    });
    if matches!(algorithm, Some("AES256" | "aws:kms" | "aws:kms:dsse")) {
        report.ok("bucket: default encryption");
    } else {
        let config =
            json!({"Rules": [{"ApplyServerSideEncryptionByDefault": {"SSEAlgorithm": "AES256"}}]});
        ctx.aws.json([
            "s3api",
            "put-bucket-encryption",
            "--bucket",
            &bucket,
            "--server-side-encryption-configuration",
            &config.to_string(),
        ])?;
        report.changed("updated", "bucket: default encryption");
    }

    let desired = bucket_policy(&ctx.partition, &bucket);
    let current = get_setting(ctx, "get-bucket-policy", &bucket)?
        .and_then(|v| str_at(&v, "/Policy").and_then(|p| serde_json::from_str::<Value>(p).ok()));
    if current.as_ref() == Some(&desired) {
        report.ok("bucket: non-TLS requests denied");
    } else {
        let policy = desired.to_string();
        ctx.aws.json(["s3api", "put-bucket-policy", "--bucket", &bucket, "--policy", &policy])?;
        report.changed("updated", "bucket: non-TLS requests denied");
    }

    let desired = lifecycle();
    let current = get_setting(ctx, "get-bucket-lifecycle-configuration", &bucket)?;
    let current_rules = current.as_ref().map_or(&[][..], |v| array_at(v, "/Rules"));
    let what = "bucket: lifecycle (bundles/ results/ leases/ 3 days, cache/ 14 days)";
    if lifecycle_summary(current_rules) == lifecycle_summary(array_at(&desired, "/Rules")) {
        report.ok(what);
    } else {
        let config = ArgFile::new(&desired.to_string())?;
        ctx.aws.json([
            "s3api",
            "put-bucket-lifecycle-configuration",
            "--bucket",
            &bucket,
            "--lifecycle-configuration",
            &config.uri(),
        ])?;
        report.changed("updated", what);
    }

    let desired = Tags::new("cache", None);
    let current = get_setting(ctx, "get-bucket-tagging", &bucket)?;
    let current_tags = current.as_ref().map_or(&[][..], |v| array_at(v, "/TagSet"));
    if tag_pairs(current_tags) == tag_pairs(desired.list().as_array().map_or(&[][..], |a| a)) {
        report.ok("bucket: tags");
    } else {
        let tagging = json!({"TagSet": desired.list()}).to_string();
        ctx.aws.json([
            "s3api",
            "put-bucket-tagging",
            "--bucket",
            &bucket,
            "--tagging",
            &tagging,
        ])?;
        report.changed("updated", "bucket: tags");
    }
    Ok(())
}

fn ensure_log_group(ctx: &Ctx, report: &mut Report, tags: &Tags) -> anyhow::Result<()> {
    let groups =
        ctx.aws.json(["logs", "describe-log-groups", "--log-group-name-prefix", LOG_GROUP])?;
    let group = array_at(&groups, "/logGroups")
        .iter()
        .find(|g| str_at(g, "/logGroupName") == Some(LOG_GROUP))
        .cloned();
    let what = format!("log group {LOG_GROUP} ({LOG_RETENTION_DAYS}-day retention)");
    let retention = LOG_RETENTION_DAYS.to_string();
    let Some(group) = group else {
        let tag_map = tags.map().to_string();
        ctx.aws.json([
            "logs",
            "create-log-group",
            "--log-group-name",
            LOG_GROUP,
            "--tags",
            &tag_map,
        ])?;
        ctx.aws.json([
            "logs",
            "put-retention-policy",
            "--log-group-name",
            LOG_GROUP,
            "--retention-in-days",
            &retention,
        ])?;
        report.changed("created", &what);
        return Ok(());
    };
    let mut changed = false;
    if group.get("retentionInDays").and_then(Value::as_u64) != Some(LOG_RETENTION_DAYS) {
        ctx.aws.json([
            "logs",
            "put-retention-policy",
            "--log-group-name",
            LOG_GROUP,
            "--retention-in-days",
            &retention,
        ])?;
        changed = true;
    }
    let arn = str_at(&group, "/logGroupArn")
        .map(str::to_string)
        .or_else(|| str_at(&group, "/arn").map(|a| a.trim_end_matches(":*").to_string()))
        .context("log group ARN")?;
    let current = ctx.aws.json(["logs", "list-tags-for-resource", "--resource-arn", &arn])?;
    let missing =
        tags.pairs().iter().any(|(k, v)| str_at(&current, &format!("/tags/{k}")) != Some(v));
    if missing {
        let tag_map = tags.map().to_string();
        ctx.aws.json(["logs", "tag-resource", "--resource-arn", &arn, "--tags", &tag_map])?;
        changed = true;
    }
    if changed {
        report.changed("updated", &what)
    } else {
        report.ok(&what)
    }
    Ok(())
}

/// The trust policy of the builder role: EC2 instances may assume it.
fn trust_policy() -> Value {
    json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": {"Service": "ec2.amazonaws.com"},
            "Action": "sts:AssumeRole",
        }],
    })
}

/// The builder role's inline policy: the project bucket's prefixes and the log group, nothing
/// else.
pub fn access_policy(partition: &str, region: &str, account: &str, bucket: &str) -> Value {
    let object = |prefix: &str| format!("arn:{partition}:s3:::{bucket}/{prefix}/*");
    let group = format!("arn:{partition}:logs:{region}:{account}:log-group:{LOG_GROUP}");
    json!({
        "Version": "2012-10-17",
        "Statement": [
            {"Sid": "ReadBundlesAndCache", "Effect": "Allow", "Action": "s3:GetObject",
             "Resource": [object("bundles"), object("cache")]},
            {"Sid": "WriteResultsAndCache", "Effect": "Allow",
             "Action": ["s3:PutObject", "s3:AbortMultipartUpload"],
             "Resource": [object("results"), object("cache")]},
            {"Sid": "ListProjectBucket", "Effect": "Allow", "Action": "s3:ListBucket",
             "Resource": format!("arn:{partition}:s3:::{bucket}")},
            {"Sid": "WriteCommandOutput", "Effect": "Allow",
             "Action": ["logs:CreateLogStream", "logs:PutLogEvents", "logs:DescribeLogStreams"],
             "Resource": [group.clone(), format!("{group}:*")]},
            {"Sid": "FindLogGroup", "Effect": "Allow", "Action": "logs:DescribeLogGroups",
             "Resource": "*"},
        ],
    })
}

/// The customer-managed policy of the SSM agent on a builder: only what Run Command needs.
///
/// | Action | Why |
/// |---|---|
/// | `ssm:UpdateInstanceInformation` (instances of this account and region) | the agent registers the instance and reports it online; `remote run` waits for that |
/// | `ec2messages:GetEndpoint`, `GetMessages` | the agent fetches Run Command messages from the message delivery service |
/// | `ec2messages:AcknowledgeMessage`, `DeleteMessage`, `FailMessage` | the agent confirms, removes, or rejects a delivered message |
/// | `ec2messages:SendReply` | the agent reports the command's status and exit code |
/// | `ssmmessages:CreateControlChannel`, `OpenControlChannel` | current agents take commands over the message gateway's control channel |
///
/// Not granted, unlike `AmazonSSMManagedInstanceCore`: parameters (`ssm:GetParameter(s)`),
/// documents, associations, inventory, patching, and data channels (interactive Session
/// Manager shells). The `ec2messages` and `ssmmessages` actions support no resource scoping.
pub fn agent_policy(partition: &str, region: &str, account: &str) -> Value {
    json!({
        "Version": "2012-10-17",
        "Statement": [
            {"Sid": "ReportInstanceOnline", "Effect": "Allow",
             "Action": "ssm:UpdateInstanceInformation",
             "Resource": format!("arn:{partition}:ec2:{region}:{account}:instance/*")},
            {"Sid": "ReceiveRunCommand", "Effect": "Allow",
             "Action": ["ec2messages:AcknowledgeMessage", "ec2messages:DeleteMessage",
                        "ec2messages:FailMessage", "ec2messages:GetEndpoint",
                        "ec2messages:GetMessages", "ec2messages:SendReply"],
             "Resource": "*"},
            {"Sid": "AgentControlChannel", "Effect": "Allow",
             "Action": ["ssmmessages:CreateControlChannel", "ssmmessages:OpenControlChannel"],
             "Resource": "*"},
        ],
    })
}

/// Creates or updates the customer-managed agent policy; returns its ARN.
fn ensure_agent_policy(ctx: &Ctx, report: &mut Report, tags: &Tags) -> anyhow::Result<String> {
    let arn = ctx.agent_policy_arn();
    let name = arn.rsplit('/').next().unwrap_or(&arn).to_string();
    let desired = agent_policy(&ctx.partition, &ctx.region, &ctx.account);
    let what = format!("IAM policy {name} (SSM agent: Run Command only)");
    let found = match ctx.aws.json(["iam", "get-policy", "--policy-arn", &arn]) {
        Ok(found) => found,
        Err(error) if error.kind == ErrorKind::NotFound => {
            ctx.aws.json([
                "iam",
                "create-policy",
                "--policy-name",
                &name,
                "--description",
                "Console build farm: the SSM agent may take Run Command messages, nothing else",
                "--policy-document",
                &desired.to_string(),
                "--tags",
                &tags.list().to_string(),
            ])?;
            report.changed("created", &what);
            return Ok(arn);
        }
        Err(error) => return Err(error.into()),
    };
    if !tags::is_project(&ctx.aws.json(["iam", "list-policy-tags", "--policy-arn", &arn])?) {
        bail!("IAM policy {name} exists without Project=console; not touching it");
    }
    let version = str_at(&found, "/Policy/DefaultVersionId").context("DefaultVersionId")?;
    let current = ctx.aws.json([
        "iam",
        "get-policy-version",
        "--policy-arn",
        &arn,
        "--version-id",
        version,
    ])?;
    let document = match current.pointer("/PolicyVersion/Document") {
        Some(Value::String(text)) => serde_json::from_str(text).ok(),
        other => other.cloned(),
    };
    if document.as_ref() == Some(&desired) {
        report.ok(&what);
        return Ok(arn);
    }
    // IAM keeps at most five versions: drop the oldest non-default one first.
    let versions = ctx.aws.json(["iam", "list-policy-versions", "--policy-arn", &arn])?;
    let versions = array_at(&versions, "/Versions");
    if versions.len() >= 5
        && let Some(oldest) = versions
            .iter()
            .filter(|v| v.get("IsDefaultVersion").and_then(Value::as_bool) != Some(true))
            .min_by_key(|v| str_at(v, "/CreateDate").and_then(clock::parse_utc).unwrap_or(0))
            .and_then(|v| str_at(v, "/VersionId"))
    {
        ctx.aws.json([
            "iam",
            "delete-policy-version",
            "--policy-arn",
            &arn,
            "--version-id",
            oldest,
        ])?;
    }
    ctx.aws.json([
        "iam",
        "create-policy-version",
        "--policy-arn",
        &arn,
        "--policy-document",
        &desired.to_string(),
        "--set-as-default",
    ])?;
    report.changed("updated", &what);
    Ok(arn)
}

fn ensure_role(ctx: &Ctx, report: &mut Report, tags: &Tags) -> anyhow::Result<()> {
    let role = ctx.role_name();
    let trust = trust_policy();
    match ctx.aws.json(["iam", "get-role", "--role-name", &role]) {
        Err(error) if error.kind == ErrorKind::NotFound => {
            ctx.aws.json([
                "iam",
                "create-role",
                "--role-name",
                &role,
                "--description",
                "Console build farm builders (SSM, project bucket, command log group)",
                "--assume-role-policy-document",
                &trust.to_string(),
                "--tags",
                &tags.list().to_string(),
            ])?;
            report.changed("created", &format!("IAM role {role}"));
        }
        Err(error) => return Err(error.into()),
        Ok(current) => {
            let current = current.get("Role").cloned().unwrap_or(Value::Null);
            if !tags::is_project(&current) {
                bail!("IAM role {role} exists without Project=console; not touching it");
            }
            if current.get("AssumeRolePolicyDocument") == Some(&trust) {
                report.ok(&format!("IAM role {role}"));
            } else {
                ctx.aws.json([
                    "iam",
                    "update-assume-role-policy",
                    "--role-name",
                    &role,
                    "--policy-document",
                    &trust.to_string(),
                ])?;
                report.changed("updated", &format!("IAM role {role}: trust policy"));
            }
        }
    }

    let agent_arn = ensure_agent_policy(ctx, report, tags)?;
    let attached = ctx.aws.json(["iam", "list-attached-role-policies", "--role-name", &role])?;
    let attached: Vec<&str> = array_at(&attached, "/AttachedPolicies")
        .iter()
        .filter_map(|p| str_at(p, "/PolicyArn"))
        .collect();
    let agent_name = agent_arn.rsplit('/').next().unwrap_or(&agent_arn);
    if attached.contains(&agent_arn.as_str()) {
        report.ok(&format!("IAM role {role}: {agent_name}"));
    } else {
        ctx.aws.json([
            "iam",
            "attach-role-policy",
            "--role-name",
            &role,
            "--policy-arn",
            &agent_arn,
        ])?;
        report.changed("updated", &format!("IAM role {role}: attached {agent_name}"));
    }
    let managed = format!("arn:{}:iam::aws:{MANAGED_SSM_POLICY}", ctx.partition);
    if attached.contains(&managed.as_str()) {
        ctx.aws.json([
            "iam",
            "detach-role-policy",
            "--role-name",
            &role,
            "--policy-arn",
            &managed,
        ])?;
        report
            .changed("updated", &format!("IAM role {role}: detached AmazonSSMManagedInstanceCore"));
    }

    let desired = access_policy(&ctx.partition, &ctx.region, &ctx.account, &ctx.bucket());
    let current = match ctx.aws.json([
        "iam",
        "get-role-policy",
        "--role-name",
        &role,
        "--policy-name",
        INLINE_POLICY,
    ]) {
        Ok(value) => value.get("PolicyDocument").cloned(),
        Err(error) if error.kind == ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let what = format!("IAM role {role}: {INLINE_POLICY} (project bucket, log group)");
    if current.as_ref() == Some(&desired) {
        report.ok(&what);
    } else {
        ctx.aws.json([
            "iam",
            "put-role-policy",
            "--role-name",
            &role,
            "--policy-name",
            INLINE_POLICY,
            "--policy-document",
            &desired.to_string(),
        ])?;
        report.changed("updated", &what);
    }

    let profile =
        match ctx.aws.json(["iam", "get-instance-profile", "--instance-profile-name", &role]) {
            Ok(value) => {
                let profile = value.get("InstanceProfile").cloned().unwrap_or(Value::Null);
                if !tags::is_project(&profile) {
                    bail!(
                        "instance profile {role} exists without Project=console; not touching it"
                    );
                }
                report.ok(&format!("instance profile {role}"));
                profile
            }
            Err(error) if error.kind == ErrorKind::NotFound => {
                let created = ctx.aws.json([
                    "iam",
                    "create-instance-profile",
                    "--instance-profile-name",
                    &role,
                    "--tags",
                    &tags.list().to_string(),
                ])?;
                report.changed("created", &format!("instance profile {role}"));
                created.get("InstanceProfile").cloned().unwrap_or(Value::Null)
            }
            Err(error) => return Err(error.into()),
        };
    let has_role =
        array_at(&profile, "/Roles").iter().any(|r| str_at(r, "/RoleName") == Some(role.as_str()));
    if has_role {
        report.ok(&format!("instance profile {role}: role attached"));
    } else {
        ctx.aws.json([
            "iam",
            "add-role-to-instance-profile",
            "--instance-profile-name",
            &role,
            "--role-name",
            &role,
        ])?;
        report.changed("updated", &format!("instance profile {role}: role attached"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bucket_denies_plain_http_for_itself_and_its_objects() {
        let policy = bucket_policy("aws", "b");
        let statement = &policy["Statement"][0];
        assert_eq!(statement["Effect"], "Deny");
        assert_eq!(statement["Condition"]["Bool"]["aws:SecureTransport"], "false");
        assert_eq!(statement["Resource"], json!(["arn:aws:s3:::b", "arn:aws:s3:::b/*"]));
    }

    #[test]
    fn lifecycle_expires_transient_prefixes_and_compares_with_what_s3_returns() {
        let config = lifecycle();
        let rules = array_at(&config, "/Rules");
        let summary = lifecycle_summary(rules);
        assert!(summary.contains(&(
            "expire-bundles".into(),
            "bundles/".into(),
            "Enabled".into(),
            3,
            0
        )));
        assert!(summary.contains(&(
            "expire-cache".into(),
            "cache/".into(),
            "Enabled".into(),
            14,
            0
        )));
        assert!(summary.contains(&(
            "abort-incomplete-uploads".into(),
            "".into(),
            "Enabled".into(),
            0,
            1
        )));
        // S3 returns the rules in another order and with extra fields: still equal.
        let mut returned: Vec<Value> = rules.iter().rev().cloned().collect();
        returned[0]["Extra"] = json!(1);
        assert_eq!(lifecycle_summary(&returned), summary);
        returned[1]["Expiration"]["Days"] = json!(30);
        assert_ne!(lifecycle_summary(&returned), summary);
    }

    #[test]
    fn builders_may_read_bundles_write_results_and_nothing_else_in_the_bucket() {
        let policy = access_policy("aws", "eu-north-1", "123456789012", "b");
        let statements = policy["Statement"].as_array().unwrap();
        let read = &statements[0];
        assert_eq!(read["Action"], "s3:GetObject");
        assert_eq!(read["Resource"], json!(["arn:aws:s3:::b/bundles/*", "arn:aws:s3:::b/cache/*"]));
        let write = &statements[1];
        assert_eq!(
            write["Resource"],
            json!(["arn:aws:s3:::b/results/*", "arn:aws:s3:::b/cache/*"])
        );
        let all = policy.to_string();
        assert!(!all.contains("s3:DeleteObject"));
        assert!(!all.contains("\"s3:*\""));
        assert!(!all.contains("leases"), "builders cannot touch leases");
        assert!(all.contains("log-group:/console/remote:*"));
    }

    #[test]
    fn the_agent_may_take_run_commands_and_nothing_else() {
        let policy = agent_policy("aws", "eu-north-1", "123456789012");
        let mut actions: Vec<String> = Vec::new();
        for statement in policy["Statement"].as_array().unwrap() {
            assert_eq!(statement["Effect"], "Allow");
            match &statement["Action"] {
                Value::String(action) => actions.push(action.clone()),
                Value::Array(list) => {
                    actions.extend(list.iter().map(|a| a.as_str().unwrap().to_string()))
                }
                other => panic!("unexpected action {other}"),
            }
        }
        actions.sort();
        assert_eq!(
            actions,
            [
                "ec2messages:AcknowledgeMessage",
                "ec2messages:DeleteMessage",
                "ec2messages:FailMessage",
                "ec2messages:GetEndpoint",
                "ec2messages:GetMessages",
                "ec2messages:SendReply",
                "ssm:UpdateInstanceInformation",
                "ssmmessages:CreateControlChannel",
                "ssmmessages:OpenControlChannel",
            ]
        );
        let text = policy.to_string();
        assert!(!text.contains("GetParameter") && !text.contains("DataChannel"));
        assert!(
            !text.contains("ssm:*") && !text.contains("secretsmanager") && !text.contains("kms")
        );
        assert_eq!(
            policy["Statement"][0]["Resource"],
            "arn:aws:ec2:eu-north-1:123456789012:instance/*"
        );
    }
}
